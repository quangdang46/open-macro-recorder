//! Glue for the misc dialogs (`ui/dialogs/misc_*.slint`) — ports of
//! `EditForms/{SettingsForm,ScheduleForm,WelcomeForm,AboutForm,TrialForm,
//! PromptForm,BulkEditTimeoutsForm,ExceptionForm,ColorPickerForm,
//! ImageOverlayForm,UpdateProgress,UpdateFailForm}.cs`. `HotkeyBindDialog`
//! is a port invention (the specified menu item launches MacroLauncher.exe).
//!
//! All logic is data-level and headless-testable: each dialog gets a
//! plain-Rust draft/spec type plus `apply_*`/`from_*` Slint wrappers, so
//! the app shell only has to instantiate the component, wire callbacks
//! and call `.show()`.
//!
//! behaviour compatibility notes:
//! - `SettingsForm.btnOK_Click` writes every `Settings.*` field after
//!   [`validate_hotkeys`] passes; `trackBar1.Value` maps to
//!   `PlaybackSpeed = 10 - Value` (Value 0 -> 9, unreachable with the
//!   slider but kept verbatim; the slider runs 1..=10 so the valid
//!   stored speed 0 round-trips instead of being rewritten to 1).
//! - `PromptForm` has a single OK button — there is no Cancel; callers
//!   that need "value even on dismiss" (`PlaybackForm.PromptInt`)
//!   read the properties before closing. See [`PromptSpec`].
//! - `ScheduleForm` maps to the app scheduler (`crates/app/src/scheduler.rs`:
//!   `schtasks.exe` on Windows, launchd on macOS, no-op on Linux —
//!   internal notes E4); the engine has no
//!   scheduler types, so [`ScheduleSpec`] is this module's data contract
//!   for the app-scheduler bead. The specified form never validates — the
//!   DateTimePicker is always valid — but our Slint port exposes the
//!   first-run value as text, so [`ScheduleSpec::validate`] is the
//!   dialog-side equivalent.
//! - Licensing verification lives in `crate::licensing::LicenseState`
//!   (engine `license` module — real serial check, trial marker);
//!   this module keeps only the UI-facing pieces (`LicenseVerify`,
//!   `TrialView`, `TrialDraft` + Slint glue).
//! - `HotkeyBindDialog` is a C#-port invention for the
//!   launcher-absent path (the specified behaviour always launched
//!   `MacroLauncher.exe` and exited); its grid is a display-only model.

use std::path::PathBuf;

use chrono::{Datelike, Timelike};
use openrecorder_engine::host::PlatformHost;
use openrecorder_engine::primitives::{
    canonical_hotkey_vk, hotkey_chords_collide, HotkeyModifiers,
};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store::MAX_RECENT_FILES;
use slint::{Model as _, ModelRc, SharedString, VecModel};

use crate::edit_flow::DelayResetMode;
use crate::hotkey::{modifiers_display as hotkey_modifiers_display, redraw_text};
use crate::licensing::display_registered_user;
use crate::{
    AboutForm, BulkEditTimeoutsForm, ExceptionForm, HotkeyBindDialog, HotkeyBindRow, PromptForm,
    ScheduleForm, SettingsForm, TrialForm, UpdateFailForm, UpdateProgressForm, WelcomeForm,
};

// ===========================================================================
// SettingsForm (499x377) — four tabs, ~30 controls -> `Settings` (37 fields)
// ===========================================================================

/// One `(vk, modifiers)` hotkey chord — the `HotkeyControl` state pair.
/// `mods` uses the `HotkeyModifiers` bit values (Alt=1 Ctrl=2 Shift=4 Win=8),
/// identical to the Slint `modifier-flags` int.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyChord {
    pub vk: i32,
    pub mods: HotkeyModifiers,
}

impl HotkeyChord {
    pub const EMPTY: Self = Self {
        vk: 0,
        mods: HotkeyModifiers::NONE,
    };

    fn from_settings(vk: i32, mods: HotkeyModifiers) -> Self {
        Self::from_i32(vk, mods.0)
    }

    fn mods_i32(self) -> i32 {
        self.mods.0
    }

    fn from_i32(vk: i32, mods: i32) -> Self {
        Self {
            // A VK is a byte code (0 = unbound): an out-of-range
            // value can never register and renders as a truncated
            // chord, so it prefills as unbound — the same rule the
            // settings load sanitize applies — instead of riding
            // through an untouched OK back into the live settings.
            // The LWin/RWin codes 91/92 likewise: the capture
            // control renders them as "None" and capture can never
            // produce them (a bare Win press is the Win modifier),
            // yet an untouched OK wrote them back and the runtime
            // armed the Win key itself. Other in-range alias
            // spellings pass through verbatim.
            vk: if (0..=255).contains(&vk) && vk != 91 && vk != 92 {
                vk
            } else {
                0
            },
            // Masked to the four defined modifier bits (Win included);
            // out-of-range bits can't form a distinct chord.
            mods: HotkeyModifiers(mods & 0x0F),
        }
    }

    fn normalized(self) -> Self {
        Self::from_i32(self.vk, self.mods.0)
    }
}

/// `trackBar1` bounds. The designer range was Min=1 Max=9
/// (PlaybackSpeed 9..=1), but PlaybackSpeed 0 is a valid stored
/// value (the load clamp's floor) the old range could not
/// represent: opening Settings and clicking OK silently rewrote
/// it to 1. Max is extended to 10 (= speed 0, one tick slower)
/// so every in-range speed round-trips.
pub const SPEED_POSITION_MIN: i32 = 1;
pub const SPEED_POSITION_MAX: i32 = 10;
/// `tbNumberOfPlaybacks` Maximum.
pub const MAX_NUMBER_OF_PLAYBACKS: i32 = 99999;
/// `Settings.UiScalePercent` bounds (whole-window accessibility
/// scale; mirrors the clamp in `Settings::ui_scale_factor`).
pub const UI_SCALE_PERCENT_MIN: i32 = 50;
pub const UI_SCALE_PERCENT_MAX: i32 = 300;

/// Verbatim `lnkSmartRec_LinkClicked` MessageBox text.
pub const SMART_REC_INFO_TEXT: &str = "By default Macro Recorder records mouse actions in absolute\r\ncoordinates (i.e. coordinates relative to the top left corner of the screen).\r\n\r\nCheck this option and Macro Recorder will\r\nattempt to record window-relative coordinates when necessary.\r\n\r\nE.g. - when you perform actions with your desktop or taskbar,\r\nMacro Recorder will record absolute screen coordinates. But as soon\r\nas you switch to a specific window, Macro Recorder will start\r\nrecording your actions in window-relative coordinates.\r\nSee the manual for more info.";

/// Parse a `WinSpinInt` text for an OK path (U2): the widget only
/// syncs its int `value` for plain-float text, so cleared/garbage
/// text (or `1,000`) must be parsed here — `None` rejects and keeps
/// the dialog open instead of silently applying the previous value.
/// Same `decimal.Parse` rules + designer clamp as the edit dialogs.
pub(crate) fn parse_spin_text(text: &str, min: i32, max: i32) -> Option<i32> {
    openrecorder_engine::parse_updown_decimal(text)
        .map(|v| v.trunc().clamp(min as f64, max as f64) as i32)
}

/// [`parse_spin_text`] for a field whose minimum is 0 and where 0
/// is a deliberate value in its own right (a bulk delay of 0, one
/// component of a schedule interval): a typed negative — or a
/// fraction in (0, 1) that truncates to 0 — rejects like garbage
/// instead of silently clamping/truncating into that 0. An
/// explicit 0 still applies, a fraction at or above 1 still
/// truncates, and over-max still clamps. Same rule the Settings
/// playback count and the WAIT timeout already apply inline.
pub(crate) fn parse_spin_text_zero_is_value(text: &str, max: i32) -> Option<i32> {
    openrecorder_engine::parse_updown_decimal(text)
        .filter(|v| *v == 0.0 || *v >= 1.0)
        .map(|v| v.trunc().clamp(0.0, max as f64) as i32)
}

/// The in-out properties of `misc_settings.slint` as plain Rust state —
/// the editable half of `SettingsForm`. Window-geometry fields are NOT
/// part of the dialog (C# doesn't edit them either).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsDraft {
    // ---- General tab ----
    pub auto_play_shell_open: bool,
    pub auto_close_shell_open: bool,
    pub disable_startup_screen: bool,
    pub play_rec_forms_on_right: bool,
    pub hide_rec_confirmation: bool,
    /// `Settings.UiScalePercent` (50..=300, applies next launch).
    pub ui_scale_percent: i32,
    /// Verbatim interface-scale spin text (U2) — parsed on OK.
    pub ui_scale_percent_text: String,
    // ---- Recording tab ----
    pub enable_mouse_rec: bool,
    pub enable_keyboard_rec: bool,
    pub spy_mode: bool,
    /// `rbRecMouse.Checked` (the "record movement also" radio).
    pub record_mouse_moves: bool,
    pub record_mouse_relative_coords: bool,
    pub record_mouse_offsets: bool,
    pub inverted_mouse: bool,
    // ---- Playback tab ----
    pub hide_play_wnd: bool,
    pub block_keyboard: bool,
    pub pause_on_mouse: bool,
    pub dont_restore_position: bool,
    pub playback_ignore_timeouts: bool,
    /// `trackBar1.Value` (1..=10); maps to `PlaybackSpeed = 10 - value`.
    pub speed_position: i32,
    pub number_of_playbacks: i32,
    /// Verbatim `tbNumberOfPlaybacks` text (U2) — parsed on OK.
    pub number_of_playbacks_text: String,
    // ---- Keyboard shortcuts tab ----
    pub pause_play: HotkeyChord,
    pub abort_play: HotkeyChord,
    pub record: HotkeyChord,
    pub abort_rec: HotkeyChord,
    pub step_by_step: HotkeyChord,
}

impl SettingsDraft {
    /// `SettingsForm_Load`: seed every control from `Settings`.
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            auto_play_shell_open: settings.auto_play_shell_open,
            auto_close_shell_open: settings.auto_close_shell_open,
            disable_startup_screen: settings.disable_startup_screen,
            play_rec_forms_on_right: settings.play_rec_forms_on_the_right,
            hide_rec_confirmation: settings.hide_recording_confirmation,
            ui_scale_percent: settings
                .ui_scale_percent
                .clamp(UI_SCALE_PERCENT_MIN, UI_SCALE_PERCENT_MAX),
            ui_scale_percent_text: settings
                .ui_scale_percent
                .clamp(UI_SCALE_PERCENT_MIN, UI_SCALE_PERCENT_MAX)
                .to_string(),
            enable_mouse_rec: settings.enable_mouse_recording,
            enable_keyboard_rec: settings.enable_keyboard_recording,
            spy_mode: settings.spy_mode,
            record_mouse_moves: settings.record_mouse_moves,
            record_mouse_relative_coords: settings.record_relative_mouse_coords,
            record_mouse_offsets: settings.record_mouse_offsets,
            inverted_mouse: settings.invert_mouse_buttons,
            hide_play_wnd: settings.hide_play_wnd,
            block_keyboard: settings.block_input_on_playback,
            pause_on_mouse: settings.pause_on_mouse,
            dont_restore_position: settings.dont_restore_mouse_position_after_playback,
            playback_ignore_timeouts: settings.playback_ignore_timeouts,
            speed_position: speed_position_from_playback_speed(settings.playback_speed),
            // Mirror the load sanitize: a negative count is garbage,
            // and clamping it to 0 would turn it into the deliberate
            // infinite-playback sentinel — seed the single-pass
            // default instead (over-max clamps like the spin).
            number_of_playbacks: normalize_number_of_playbacks(settings.number_of_playbacks),
            number_of_playbacks_text: normalize_number_of_playbacks(settings.number_of_playbacks)
                .to_string(),
            pause_play: HotkeyChord::from_settings(
                settings.pause_play_key,
                settings.pause_play_key_mod,
            ),
            abort_play: HotkeyChord::from_settings(
                settings.abort_play_key,
                settings.abort_play_key_mod,
            ),
            record: HotkeyChord::from_settings(settings.record_key, settings.record_key_mod),
            abort_rec: HotkeyChord::from_settings(
                settings.abort_rec_key,
                settings.abort_rec_key_mod,
            ),
            step_by_step: HotkeyChord::from_settings(
                settings.step_by_step_play_key,
                settings.step_by_step_play_key_mod,
            ),
        }
    }

    /// `btnOK_Click` write-back — call only after [`validate_hotkeys`]
    /// succeeds (the specified handler returns early on failure and leaves the
    /// form open). Does NOT persist; the caller runs
    /// `settings_store::save_settings`.
    pub fn apply_to_settings(&self, settings: &mut Settings) {
        settings.record_mouse_moves = self.record_mouse_moves;
        settings.playback_speed = playback_speed_from_position(self.speed_position);
        settings.number_of_playbacks = normalize_number_of_playbacks(self.number_of_playbacks);
        settings.auto_play_shell_open = self.auto_play_shell_open;
        settings.enable_mouse_recording = self.enable_mouse_rec;
        settings.enable_keyboard_recording = self.enable_keyboard_rec;
        settings.auto_close_shell_open = self.auto_close_shell_open;
        settings.invert_mouse_buttons = self.inverted_mouse;
        settings.disable_startup_screen = self.disable_startup_screen;
        // Normalized on write-back too: a draft chord built
        // outside the prefill/form paths must not mint a VK or
        // modifier value the dialog cannot represent.
        let pause_play = self.pause_play.normalized();
        let abort_play = self.abort_play.normalized();
        let abort_rec = self.abort_rec.normalized();
        let record = self.record.normalized();
        let step_by_step = self.step_by_step.normalized();
        settings.pause_play_key = pause_play.vk;
        settings.pause_play_key_mod = pause_play.mods;
        settings.abort_play_key = abort_play.vk;
        settings.abort_play_key_mod = abort_play.mods;
        settings.abort_rec_key = abort_rec.vk;
        settings.abort_rec_key_mod = abort_rec.mods;
        settings.record_key = record.vk;
        settings.record_key_mod = record.mods;
        settings.step_by_step_play_key = step_by_step.vk;
        settings.step_by_step_play_key_mod = step_by_step.mods;
        settings.spy_mode = self.spy_mode;
        settings.playback_ignore_timeouts = self.playback_ignore_timeouts;
        settings.hide_play_wnd = self.hide_play_wnd;
        settings.dont_restore_mouse_position_after_playback = self.dont_restore_position;
        settings.record_relative_mouse_coords = self.record_mouse_relative_coords;
        settings.record_mouse_offsets = self.record_mouse_offsets;
        settings.pause_on_mouse = self.pause_on_mouse;
        settings.block_input_on_playback = self.block_keyboard;
        settings.play_rec_forms_on_the_right = self.play_rec_forms_on_right;
        settings.hide_recording_confirmation = self.hide_rec_confirmation;
        settings.ui_scale_percent = self
            .ui_scale_percent
            .clamp(UI_SCALE_PERCENT_MIN, UI_SCALE_PERCENT_MAX);
    }

    /// `ValidateHotkeys` — the five duplicate-chord checks in the specified
    /// order, returning the verbatim MessageBox text of the first hit.
    /// Chords compare on `(vk, modifiers)` exactly like
    /// `Hotkey == Hotkey && HotkeyModifiersNative == HotkeyModifiersNative`,
    /// except VKs compare through `canonical_hotkey_vk`: alias
    /// spellings of one physical key (generic vs left-hand
    /// modifiers, Print vs Snapshot — hand-edited stores can carry
    /// either) grab the same key on the Linux/macOS backends, so
    /// they conflict like exact duplicates. Unbound chords
    /// (`vk == 0`, via Backspace/Delete or a
    /// modifier-only capture) never conflict: registration skips them
    /// outright, so clearing two actions at once must not be rejected
    /// as assigning "the same hotkey" to both.
    pub fn validate_hotkeys(&self) -> Result<(), HotkeyConflict> {
        self.validate_hotkeys_against(None)
    }

    /// [`validate_hotkeys`] for an OK against stored `settings`: a
    /// conflicting pair whose chords are both unchanged from the
    /// stored config (hand-edited / older version) does not reject
    /// — the user must still be able to save unrelated edits, and
    /// representable stored chords round-trip untouched (an
    /// unrepresentable VK/modifier heals to unbound/masked on
    /// commit). Changing either
    /// chord of a pair into a conflict rejects as usual. Chord
    /// comparison uses the canonical modifier bits (Win included),
    /// so Win+Ctrl and Ctrl are different chords.
    fn validate_hotkey_changes(&self, settings: &Settings) -> Result<(), HotkeyConflict> {
        self.validate_hotkeys_against(Some(settings))
    }

    /// The launcher-entry counterpart of [`validate_hotkey_changes`]:
    /// the launcher's edit/enable paths refuse to arm an enabled
    /// entry on the Record / Step-by-step chord (those chords are
    /// armed by this window whenever it is open and never by the
    /// launcher, so the two processes race first-wins and one side
    /// silently never fires), but this dialog could create the
    /// same conflict from the other direction by moving Record or
    /// Step-by-step onto an enabled entry's chord — the OK saved,
    /// and the loser only surfaced later as a generic "taken by
    /// another app" warning or a dead macro hotkey. Reject a
    /// chord *change* onto an enabled entry's chord, with the
    /// same transition semantics as the launcher side: a stored
    /// Record/Step chord already on an entry's chord stays
    /// saveable while untouched (unrelated edits must not wedge),
    /// disabled or unbound entries never conflict, and chords
    /// compare by effective form (alias VK spellings and stray
    /// modifier bits collide, the Win bit distinguishes).
    /// Play/Pause and Abort-playback stay exempt, matching the
    /// launcher side's dual-use policy for those chords.
    /// Abort-record is exempt only while it shares the
    /// Abort-playback chord (that same dual use); a distinct
    /// Abort-record chord conflicts like Record, whether this
    /// dialog moves Abort-record onto an entry or moves
    /// Abort-playback away and strands a distinct Abort-record
    /// on one. `entries` is `(vk, modifier, enabled)` per stored
    /// launcher entry, as currently persisted.
    pub fn validate_launcher_entry_conflicts(
        &self,
        settings: &Settings,
        entries: impl IntoIterator<Item = (i32, i32, bool)>,
    ) -> Result<(), HotkeyConflict> {
        let entries: Vec<(i32, i32, bool)> = entries.into_iter().collect();
        let checks = [
            (
                self.record,
                HotkeyChord::from_settings(settings.record_key, settings.record_key_mod),
                "Sorry, you can't assign the same hotkey to 'Record' and an enabled \
                 launcher entry. Choose a different hotkey, or change or disable \
                 the launcher entry first.",
                SettingsErrorField::RecordHotkey,
            ),
            (
                self.step_by_step,
                HotkeyChord::from_settings(
                    settings.step_by_step_play_key,
                    settings.step_by_step_play_key_mod,
                ),
                "Sorry, you can't assign the same hotkey to 'Step-by-step play' and \
                 an enabled launcher entry. Choose a different hotkey, or change \
                 or disable the launcher entry first.",
                SettingsErrorField::StepByStepHotkey,
            ),
        ];
        for (draft, stored, message, field) in checks {
            // Effective-chord unchanged: respelling the stored
            // chord to its alias VK arms the same chord, so a
            // pre-existing conflict stays exempt.
            let unchanged = canonical_hotkey_vk(draft.vk) == canonical_hotkey_vk(stored.vk)
                && draft.mods.canonical() == stored.mods.canonical();
            // 91/92 (LWin/RWin) arm nothing once healed to
            // unbound, so they conflict with nothing either.
            if unchanged || !(1..=255).contains(&draft.vk) || matches!(draft.vk, 91 | 92) {
                continue;
            }
            if entries.iter().any(|&(vk, modifier, enabled)| {
                enabled
                    && (1..=255).contains(&vk)
                    && !matches!(vk, 91 | 92)
                    && canonical_hotkey_vk(vk) == canonical_hotkey_vk(draft.vk)
                    && HotkeyModifiers(modifier).canonical() == draft.mods.canonical()
            }) {
                return Err(HotkeyConflict { message, field });
            }
        }
        // Distinct Abort-record (see the doc comment): reject a
        // change that leaves it on an enabled entry's chord. A
        // stored distinct Abort-record already on the chord is a
        // pre-existing conflict and stays saveable while
        // untouched; a stored chord shared with Abort-playback
        // was dual use, so stranding it by moving Abort-playback
        // away is a new conflict and rejects on that field.
        let stored_rec =
            HotkeyChord::from_settings(settings.abort_rec_key, settings.abort_rec_key_mod);
        let stored_abort_play =
            HotkeyChord::from_settings(settings.abort_play_key, settings.abort_play_key_mod);
        let rec_unchanged = canonical_hotkey_vk(self.abort_rec.vk)
            == canonical_hotkey_vk(stored_rec.vk)
            && self.abort_rec.mods.canonical() == stored_rec.mods.canonical();
        let preexisting = rec_unchanged
            && !hotkey_chords_collide(
                stored_rec.vk,
                stored_rec.mods,
                stored_abort_play.vk,
                stored_abort_play.mods,
            );
        if !preexisting
            && !hotkey_chords_collide(
                self.abort_rec.vk,
                self.abort_rec.mods,
                self.abort_play.vk,
                self.abort_play.mods,
            )
            && entries.iter().any(|&(vk, modifier, enabled)| {
                enabled
                    && hotkey_chords_collide(
                        vk,
                        HotkeyModifiers(modifier),
                        self.abort_rec.vk,
                        self.abort_rec.mods,
                    )
            })
        {
            return Err(HotkeyConflict {
                message: "Sorry, you can't assign the same hotkey to 'Abort record' and \
                          an enabled launcher entry. Choose a different hotkey, or \
                          change or disable the launcher entry first.",
                field: if rec_unchanged {
                    SettingsErrorField::AbortPlayHotkey
                } else {
                    SettingsErrorField::AbortRecHotkey
                },
            });
        }
        Ok(())
    }

    fn validate_hotkeys_against(&self, stored: Option<&Settings>) -> Result<(), HotkeyConflict> {
        // The Pause key (VK 19) is capturable here, but it cannot
        // persist as the Play/Pause chord: the settings load
        // migration resets a stored `PausePlayKey == 19` to
        // Ctrl+P, so accepting it would arm Pause for this
        // session and silently revert on the next launch. Reject
        // it up front instead (the other actions have no such
        // migration and may use the Pause key). A stored config
        // can never carry 19 past load, so this cannot wedge an
        // unrelated edit.
        if self.pause_play.normalized().vk == 0x13 {
            return Err(HotkeyConflict {
                message: "Sorry, you can't assign the Pause key to 'Play/Pause' — \
                          it would not survive a restart. Please assign a different key.",
                field: SettingsErrorField::PausePlayHotkey,
            });
        }
        // (draft a, draft b, stored a, stored b, message)
        let stored_chords = stored.map(|s| {
            (
                HotkeyChord::from_settings(s.pause_play_key, s.pause_play_key_mod),
                HotkeyChord::from_settings(s.abort_play_key, s.abort_play_key_mod),
                HotkeyChord::from_settings(s.record_key, s.record_key_mod),
                HotkeyChord::from_settings(s.abort_rec_key, s.abort_rec_key_mod),
                HotkeyChord::from_settings(s.step_by_step_play_key, s.step_by_step_play_key_mod),
            )
        });
        // Effective-chord unchanged: respelling a stored chord to
        // its alias VK (or dropping stray modifier bits) arms the
        // same chord, so a pre-existing conflict stays exempt.
        let unchanged = |draft: HotkeyChord, stored: Option<HotkeyChord>| {
            stored.is_some_and(|s| {
                canonical_hotkey_vk(draft.vk) == canonical_hotkey_vk(s.vk)
                    && draft.mods.canonical() == s.mods.canonical()
            })
        };
        let pairs = [
            (
                self.pause_play,
                self.record,
                stored_chords.map(|c| c.0),
                stored_chords.map(|c| c.2),
                "Sorry, you can't assign the same hotkey to 'Record' and 'Play/Pause'",
                SettingsErrorField::RecordHotkey,
            ),
            (
                self.step_by_step,
                self.pause_play,
                stored_chords.map(|c| c.4),
                stored_chords.map(|c| c.0),
                "Sorry, you can't assign the same hotkey to 'Step-by-step play' and 'Play/Pause'",
                SettingsErrorField::StepByStepHotkey,
            ),
            (
                self.step_by_step,
                self.record,
                stored_chords.map(|c| c.4),
                stored_chords.map(|c| c.2),
                "Sorry, you can't assign the same hotkey to 'Record' and 'Step-by-step play'",
                SettingsErrorField::RecordHotkey,
            ),
            (
                self.pause_play,
                self.abort_play,
                stored_chords.map(|c| c.0),
                stored_chords.map(|c| c.1),
                "Sorry, you can't assign the same hotkey to 'Abort playback' and 'Play/Pause'",
                SettingsErrorField::AbortPlayHotkey,
            ),
            (
                self.record,
                self.abort_rec,
                stored_chords.map(|c| c.2),
                stored_chords.map(|c| c.3),
                "Sorry, you can't assign the same hotkey to 'Record' and 'Abort record'",
                SettingsErrorField::RecordHotkey,
            ),
        ];
        for (a, b, stored_a, stored_b, message, field) in pairs {
            // Compare the chords that will actually be armed
            // (canonical modifiers, Win included): Ctrl next to a
            // stored Win+Ctrl chord is not a duplicate.
            // Only armable VKs can conflict: an unbound (0),
            // out-of-byte-range, or LWin/RWin (91/92, healed to
            // unbound) chord arms nothing, like the registration
            // skip.
            if (1..=255).contains(&a.vk)
                && !matches!(a.vk, 91 | 92)
                && (1..=255).contains(&b.vk)
                && !matches!(b.vk, 91 | 92)
                && canonical_hotkey_vk(a.vk) == canonical_hotkey_vk(b.vk)
                && a.mods.canonical() == b.mods.canonical()
                && !(unchanged(a, stored_a) && unchanged(b, stored_b))
            {
                return Err(HotkeyConflict { message, field });
            }
        }
        Ok(())
    }

    /// `btnOK_Click` end-to-end: validate, then write into `settings`.
    /// Returns the conflict (dialog stays open) or `Ok` after applying.
    /// Unparseable playbacks text rejects the same way (U2) — the
    /// message rides the same error channel the shell already shows.
    pub fn commit(&self, settings: &mut Settings) -> Result<(), HotkeyConflict> {
        // Not `parse_spin_text`'s plain designer clamp: 0 is the
        // deliberate infinite-playback sentinel, so a typed
        // negative — or a fraction in (0, 1) that truncates to 0 —
        // must reject like garbage instead of silently committing
        // infinite playback. An explicit 0 still means infinite,
        // and over-max still clamps.
        let number_of_playbacks =
            openrecorder_engine::parse_updown_decimal(&self.number_of_playbacks_text)
                .filter(|v| *v == 0.0 || *v >= 1.0)
                .map(|v| v.trunc().clamp(0.0, MAX_NUMBER_OF_PLAYBACKS as f64) as i32)
                .ok_or(HotkeyConflict {
                    message: "Invalid number in \"Number of playbacks\".",
                    field: SettingsErrorField::NumberOfPlaybacks,
                })?;
        let ui_scale_percent = parse_spin_text(
            &self.ui_scale_percent_text,
            UI_SCALE_PERCENT_MIN,
            UI_SCALE_PERCENT_MAX,
        )
        .ok_or(HotkeyConflict {
            message: "Invalid number in \"Interface scale\".",
            field: SettingsErrorField::InterfaceScale,
        })?;
        self.validate_hotkey_changes(settings)?;
        let mut draft = self.clone();
        draft.number_of_playbacks = number_of_playbacks;
        draft.ui_scale_percent = ui_scale_percent;
        draft.apply_to_settings(settings);
        Ok(())
    }

    /// `btnOK_Click` + persist as one step: validate, apply, then run
    /// `persist` on the result. A persist failure rolls `settings`
    /// back to its pre-OK state — the shell keeps the dialog open for
    /// a retry, and a Cancel after the failed save must not silently
    /// keep (and later persist) edits the user never confirmed.
    pub fn commit_and_persist(
        &self,
        settings: &mut Settings,
        persist: impl FnOnce(&Settings) -> std::io::Result<()>,
    ) -> Result<(), SettingsCommitError> {
        let snapshot = settings.clone();
        self.commit(settings)
            .map_err(SettingsCommitError::Conflict)?;
        if let Err(e) = persist(settings) {
            *settings = snapshot;
            return Err(SettingsCommitError::Persist(e));
        }
        Ok(())
    }
}

/// Stored/draft playback count -> representable value: 0 (infinite)
/// and in-range counts pass, over-max clamps to the spin maximum,
/// and a negative resets to the single-pass default — clamping it
/// to 0 would silently turn garbage into infinite playback (the
/// same rule the settings load sanitize applies).
fn normalize_number_of_playbacks(value: i32) -> i32 {
    if value < 0 {
        1
    } else {
        value.min(MAX_NUMBER_OF_PLAYBACKS)
    }
}

/// Why a Settings OK did not take effect; the dialog stays open in
/// both cases and the live settings are untouched.
#[derive(Debug)]
pub enum SettingsCommitError {
    /// Hotkey conflict / invalid number — verbatim MessageBox text.
    Conflict(HotkeyConflict),
    /// Persisting the committed settings failed (rolled back).
    Persist(std::io::Error),
}

/// `Settings.PlaybackSpeed -> trackBar1.Value` (`10 - speed`), clamped to
/// the trackbar range like the the desktop UI setter would require.
fn speed_position_from_playback_speed(speed: i32) -> i32 {
    // Clamp the speed first: `10 - i32::MIN` would overflow (and
    // wrap to the wrong end of the slider in release builds), so
    // an extreme crafted value must land on the nearest end.
    10 - speed.clamp(0, 9)
}

/// `trackBar1.Value -> Settings.PlaybackSpeed` (`btnOK_Click` verbatim:
/// Value 0 -> 9, else `10 - Value`). Positions outside the slider
/// range clamp to the nearest valid speed instead of producing
/// an out-of-range one (or overflowing at `i32::MIN`).
pub fn playback_speed_from_position(position: i32) -> i32 {
    if position == 0 {
        9
    } else {
        10i32.saturating_sub(position).clamp(0, 9)
    }
}

/// First failing check of a Settings OK (hotkey pair or spin text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyConflict {
    /// Verbatim `MessageBox.Show` text (title is always `"Error"`).
    pub message: &'static str,
    /// The field to reveal after the message: OK validates every
    /// tab at once, so the bad field may sit on a tab that is not
    /// showing — naming it in the message alone left the user
    /// hunting through tabs. For a hotkey pair this is the first
    /// action the message names (both live on the same tab).
    pub field: SettingsErrorField,
}

/// A Settings field an OK validation error can point at, with the
/// tab holding it (General 0, Recording 1, Playback 2, Keyboard
/// shortcuts 3 — designer add-order in `misc_settings.slint`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsErrorField {
    /// "Number of playbacks" spin — Playback tab.
    NumberOfPlaybacks,
    /// "Interface scale" spin — General tab.
    InterfaceScale,
    /// Play/Pause hotkey control — Keyboard shortcuts tab.
    PausePlayHotkey,
    /// Abort playback hotkey control — Keyboard shortcuts tab.
    AbortPlayHotkey,
    /// Record hotkey control — Keyboard shortcuts tab.
    RecordHotkey,
    /// Abort record hotkey control — Keyboard shortcuts tab.
    AbortRecHotkey,
    /// Step-by-step hotkey control — Keyboard shortcuts tab.
    StepByStepHotkey,
}

impl SettingsErrorField {
    /// Tab index holding this field.
    pub fn tab(self) -> i32 {
        match self {
            Self::InterfaceScale => 0,
            Self::NumberOfPlaybacks => 2,
            Self::PausePlayHotkey
            | Self::AbortPlayHotkey
            | Self::RecordHotkey
            | Self::AbortRecHotkey
            | Self::StepByStepHotkey => 3,
        }
    }

    /// Code for the form's `reveal-error-field` function.
    fn reveal_code(self) -> i32 {
        match self {
            Self::NumberOfPlaybacks => 0,
            Self::InterfaceScale => 1,
            Self::PausePlayHotkey => 2,
            Self::AbortPlayHotkey => 3,
            Self::RecordHotkey => 4,
            Self::AbortRecHotkey => 5,
            Self::StepByStepHotkey => 6,
        }
    }
}

// ---- Slint wrappers -------------------------------------------------------

/// Read the live form state into a [`SettingsDraft`].
pub fn settings_draft_from_form(form: &SettingsForm) -> SettingsDraft {
    SettingsDraft {
        auto_play_shell_open: form.get_auto_play_shell_open(),
        auto_close_shell_open: form.get_auto_close_shell_open(),
        disable_startup_screen: form.get_disable_startup_screen(),
        play_rec_forms_on_right: form.get_play_rec_forms_on_right(),
        hide_rec_confirmation: form.get_hide_rec_confirmation(),
        ui_scale_percent: form.get_ui_scale_percent(),
        ui_scale_percent_text: form.get_ui_scale_percent_text().to_string(),
        enable_mouse_rec: form.get_enable_mouse_rec(),
        enable_keyboard_rec: form.get_enable_keyboard_rec(),
        spy_mode: form.get_spy_mode(),
        record_mouse_moves: form.get_record_mouse_moves(),
        record_mouse_relative_coords: form.get_record_mouse_relative_coords(),
        record_mouse_offsets: form.get_record_mouse_offsets(),
        inverted_mouse: form.get_inverted_mouse(),
        hide_play_wnd: form.get_hide_play_wnd(),
        block_keyboard: form.get_block_keyboard(),
        pause_on_mouse: form.get_pause_on_mouse(),
        dont_restore_position: form.get_dont_restore_position(),
        playback_ignore_timeouts: form.get_playback_ignore_timeouts(),
        speed_position: form.get_speed_position() as i32,
        number_of_playbacks: form.get_number_of_playbacks(),
        number_of_playbacks_text: form.get_number_of_playbacks_text().to_string(),
        pause_play: HotkeyChord::from_i32(
            form.get_hk_pause_play_vk(),
            form.get_hk_pause_play_mods(),
        ),
        abort_play: HotkeyChord::from_i32(
            form.get_hk_abort_play_vk(),
            form.get_hk_abort_play_mods(),
        ),
        record: HotkeyChord::from_i32(form.get_hk_record_vk(), form.get_hk_record_mods()),
        abort_rec: HotkeyChord::from_i32(form.get_hk_abort_rec_vk(), form.get_hk_abort_rec_mods()),
        step_by_step: HotkeyChord::from_i32(
            form.get_hk_step_by_step_vk(),
            form.get_hk_step_by_step_mods(),
        ),
    }
}

/// Push a draft into the form (`SettingsForm_Load` equivalent). The
/// checkbox/radio enablement and autoplay->autoclose coupling live in the
/// `.slint` `changed` handlers, matching the specified `*_CheckedChanged` methods.
pub fn apply_settings_draft_to_form(draft: &SettingsDraft, form: &SettingsForm) {
    form.set_auto_play_shell_open(draft.auto_play_shell_open);
    form.set_auto_close_shell_open(draft.auto_close_shell_open);
    form.set_disable_startup_screen(draft.disable_startup_screen);
    form.set_play_rec_forms_on_right(draft.play_rec_forms_on_right);
    form.set_hide_rec_confirmation(draft.hide_rec_confirmation);
    form.set_ui_scale_percent(draft.ui_scale_percent);
    form.set_ui_scale_percent_text(draft.ui_scale_percent.to_string().into());
    form.set_enable_mouse_rec(draft.enable_mouse_rec);
    // `SettingsForm_Load` freezes rbRecMouse/rbNoRecMouse `.Enabled` at
    // the load-time `cbEnableMouseRec.Checked` — `CheckedChanged` only
    // toggles `grpMouse.Enabled`, never the radios' own flag.
    form.set_mouse_radios_enabled(draft.enable_mouse_rec);
    form.set_enable_keyboard_rec(draft.enable_keyboard_rec);
    form.set_spy_mode(draft.spy_mode);
    form.set_record_mouse_moves(draft.record_mouse_moves);
    form.set_record_mouse_relative_coords(draft.record_mouse_relative_coords);
    form.set_record_mouse_offsets(draft.record_mouse_offsets);
    form.set_inverted_mouse(draft.inverted_mouse);
    form.set_hide_play_wnd(draft.hide_play_wnd);
    form.set_block_keyboard(draft.block_keyboard);
    form.set_pause_on_mouse(draft.pause_on_mouse);
    form.set_dont_restore_position(draft.dont_restore_position);
    form.set_playback_ignore_timeouts(draft.playback_ignore_timeouts);
    form.set_speed_position(draft.speed_position as f32);
    form.set_number_of_playbacks(draft.number_of_playbacks);
    form.set_number_of_playbacks_text(draft.number_of_playbacks.to_string().into());
    form.set_hk_pause_play_vk(draft.pause_play.vk);
    form.set_hk_pause_play_mods(draft.pause_play.mods_i32());
    form.set_hk_abort_play_vk(draft.abort_play.vk);
    form.set_hk_abort_play_mods(draft.abort_play.mods_i32());
    form.set_hk_record_vk(draft.record.vk);
    form.set_hk_record_mods(draft.record.mods_i32());
    form.set_hk_abort_rec_vk(draft.abort_rec.vk);
    form.set_hk_abort_rec_mods(draft.abort_rec.mods_i32());
    form.set_hk_step_by_step_vk(draft.step_by_step.vk);
    form.set_hk_step_by_step_mods(draft.step_by_step.mods_i32());
    // C# SettingsForm_Load order: `cbAutoPlayShellOpen.Checked` is set
    // first and its CheckedChanged fires during Load only when the stored
    // value is true (designer default is false) — in that case the handler
    // sets `cbAutoCloseShellOpen.Enabled = true` anyway. When autoplay is
    // false the handler never fires, so `Enabled` keeps its designer
    // default `true`. Either way `cbAutoCloseShellOpen` is ENABLED after
    // Load regardless of `AutoPlayShellOpen`, while its Checked state is
    // whatever `Settings.AutoCloseShellOpen` holds (line 132 runs last).
    // The slint `changed auto-play-shell-open` handler may already have
    // run while the draft was applied, so set the final value last.
    form.set_auto_close_enabled(true);
}

/// `SettingsForm_Load` + `btnOK_Click` in one: load `settings` into the
/// form and return the draft to commit on `ok()`.
pub fn load_settings_form(form: &SettingsForm, settings: &Settings) {
    apply_settings_draft_to_form(&SettingsDraft::from_settings(settings), form);
}

/// `btnOK_Click`: read the form, validate hotkeys, apply to `settings`.
/// On conflict returns `Err` and leaves `settings` untouched (the shell
/// shows `conflict.message` as a MessageBox and keeps the dialog open).
pub fn save_settings_form(
    form: &SettingsForm,
    settings: &mut Settings,
) -> Result<(), HotkeyConflict> {
    settings_draft_from_form(form).commit(settings)
}

/// After a Settings OK validation error: switch to the tab holding
/// the bad field and focus it (spin text selected but kept verbatim
/// for editing), so dismissing the error message lands the user on
/// the field to fix instead of whichever tab happened to be showing.
pub fn reveal_settings_error(form: &SettingsForm, conflict: &HotkeyConflict) {
    form.invoke_reveal_error_field(conflict.field.reveal_code());
}

// ===========================================================================
// PromptForm (292x120, TopMost) — generic integer/string/multiline prompt
// ===========================================================================

/// `PromptForm.PromptMode` (Integer=0, String=1, StringMultiLine=2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    Integer,
    String,
    StringMultiLine,
}

impl PromptMode {
    fn to_i32(self) -> i32 {
        match self {
            Self::Integer => 0,
            Self::String => 1,
            Self::StringMultiLine => 2,
        }
    }

    fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::String,
            2 => Self::StringMultiLine,
            _ => Self::Integer,
        }
    }
}

/// Designer defaults: Min=0, Max=100000, Value=1, Text="OK".
pub const PROMPT_DEFAULT_MIN: i32 = 0;
pub const PROMPT_DEFAULT_MAX: i32 = 100000;
pub const PROMPT_DEFAULT_INT: i32 = 1;
pub const PROMPT_DEFAULT_OK_TEXT: &str = "OK";
/// `PromptForm` ctor `Text` when `PromptText` was never assigned.
pub const PROMPT_DEFAULT_TITLE: &str = "Enter a value";

/// The full prompt configuration — mirrors the `PromptForm` public
/// properties (`Mode`, `PromptText`, `OkButtonText`, `MinValue`,
/// `MaxValue`, `IntValue`, `StringValue`).
#[derive(Debug, Clone, PartialEq)]
pub struct PromptSpec {
    pub mode: PromptMode,
    /// Empty -> the slint shows "Enter a value:" / title "Enter a value".
    pub prompt_text: String,
    /// `promptForm.Text` override — only `FindCommand` sets it
    /// ("Find command"); empty -> title follows `prompt_text` like the
    /// `PromptText` setter does (`lblPrompt.Text` + `this.Text`).
    pub window_title: String,
    pub ok_button_text: String,
    pub min_value: i32,
    pub max_value: i32,
    pub int_value: i32,
    /// Verbatim integer-spin text read back from the form (U2);
    /// empty for specs that never went through a form.
    pub int_text: String,
    pub string_value: String,
    /// Select the whole string value when the prompt takes focus
    /// (Find prefill: typing replaces, Enter repeats the search).
    /// Other prompts keep the plain caret-at-focus behaviour.
    pub select_all_on_focus: bool,
    /// 0 is a deliberate value for this prompt (Play-X-times:
    /// infinite playback; REPEAT prompt-for-count: zero repeats,
    /// skip the loop): OK validation must reject a typed negative
    /// or a fraction truncating to 0 instead of
    /// clamping/truncating it into that 0, like the Settings spin,
    /// and a dismiss read-back reverts to the previous value
    /// instead of the clamped 0. Not a form property — the shell
    /// passes it to the read-back from the spec it showed.
    pub zero_is_sentinel: bool,
}

impl PromptSpec {
    /// `new PromptForm { Mode = mode }` with designer defaults.
    pub fn new(mode: PromptMode) -> Self {
        Self {
            mode,
            prompt_text: String::new(),
            window_title: String::new(),
            ok_button_text: PROMPT_DEFAULT_OK_TEXT.to_string(),
            min_value: PROMPT_DEFAULT_MIN,
            max_value: PROMPT_DEFAULT_MAX,
            int_value: PROMPT_DEFAULT_INT,
            int_text: String::new(),
            string_value: String::new(),
            select_all_on_focus: false,
            zero_is_sentinel: false,
        }
    }

    // ---- verbatim call sites -------------------------------------------

    /// `MainForm.FindCommand` — string mode; the only caller that sets
    /// `promptForm.Text = "Find command"` after `PromptText`.
    /// `query` is the previous Find query, prefilled and selected so
    /// Enter repeats/advances and typing starts a fresh query.
    pub fn for_find(query: &str) -> Self {
        Self {
            mode: PromptMode::String,
            prompt_text: "Enter label, filename, window-title, coordinates, anything".to_string(),
            window_title: "Find command".to_string(),
            string_value: query.to_string(),
            select_all_on_focus: true,
            ..Self::new(PromptMode::String)
        }
    }

    /// `MainForm.BulkEditCoordsViaPrompt` — integer, -2000..=2000.
    pub fn for_bulk_coord_delta(is_x: bool) -> Self {
        Self {
            mode: PromptMode::Integer,
            prompt_text: if is_x {
                "Shift all mouse commands X-coordinate by:"
            } else {
                "Shift all mouse commands Y-coordinate by:"
            }
            .to_string(),
            min_value: -2000,
            max_value: 2000,
            ..Self::new(PromptMode::Integer)
        }
    }

    /// `MainForm.PlayNTimes` — integer, OK button reads "Play".
    /// The count lands in `NumberOfPlaybacks`, so 0 is the
    /// infinite sentinel (see [`Self::zero_is_sentinel`]).
    pub fn for_play_count() -> Self {
        Self {
            mode: PromptMode::Integer,
            prompt_text: "Enter the number of playbacks".to_string(),
            ok_button_text: "Play".to_string(),
            zero_is_sentinel: true,
            ..Self::new(PromptMode::Integer)
        }
    }

    /// `PlaybackForm.PromptInt` — integer with a caller-chosen
    /// default; its only caller is the REPEAT prompt-for-count,
    /// where 0 repeats deliberately skips the loop (see
    /// [`Self::zero_is_sentinel`]).
    /// NOTE: C# reads `IntValue` even when the dialog is dismissed; the
    /// shell should read [`PromptSpec::int_result`] before closing.
    pub fn for_playback_int(prompt_text: &str, default: i32) -> Self {
        Self {
            mode: PromptMode::Integer,
            prompt_text: prompt_text.to_string(),
            int_value: default,
            zero_is_sentinel: true,
            ..Self::new(PromptMode::Integer)
        }
    }

    /// `PlaybackForm.PromptString` — string or multiline.
    pub fn for_playback_string(prompt_text: &str, multiline: bool) -> Self {
        Self {
            mode: if multiline {
                PromptMode::StringMultiLine
            } else {
                PromptMode::String
            },
            prompt_text: prompt_text.to_string(),
            ..Self::new(PromptMode::String)
        }
    }

    /// `IntValue` — clamped into `[min_value, max_value]` like the
    /// the desktop UI `NumericUpDown` would hold it.
    pub fn int_result(&self) -> i32 {
        self.int_value.clamp(self.min_value, self.max_value)
    }

    /// OK-path validation (U2): parse the verbatim spin text.
    /// `None` = cleared/garbage text — the shell keeps the prompt
    /// open instead of silently using the previous value. Dismiss
    /// paths keep using [`Self::int_result`] (C# reads `Value`
    /// after any close, and invalid text reverts there).
    pub fn validated_int_result(&self) -> Option<i32> {
        if self.zero_is_sentinel {
            // Not `parse_spin_text`'s plain clamp: it turned a
            // typed "-5" (clamp) or "0.5" (truncate) into the
            // deliberate 0 (infinite playback / zero repeats).
            // Mirror the Settings NumberOfPlaybacks rule —
            // explicit 0 still applies, over-max still clamps.
            return parse_spin_text_zero_is_value(&self.int_text, self.max_value);
        }
        parse_spin_text(&self.int_text, self.min_value, self.max_value)
    }

    /// `StringValue`.
    pub fn string_result(&self) -> String {
        self.string_value.clone()
    }
}

/// Read the live form into a spec (values already clamped by the widget;
/// re-clamped here for headless callers). `zero_is_sentinel` is not
/// a form property — the shell passes it from the spec it showed,
/// so OK validation and the dismiss read-back both see it: with
/// the flag, a typed negative / fraction-to-zero reverts to the
/// widget's previous value on dismiss instead of the clamped 0
/// (the widget int only syncs for in-range text, so it still
/// holds that previous value).
pub fn prompt_spec_from_form(form: &PromptForm, zero_is_sentinel: bool) -> PromptSpec {
    let int_text = form.get_int_value_text();
    let parsed = if zero_is_sentinel {
        parse_spin_text_zero_is_value(int_text.as_ref(), form.get_max_value())
    } else {
        parse_spin_text(
            int_text.as_ref(),
            form.get_min_value(),
            form.get_max_value(),
        )
    };
    PromptSpec {
        mode: PromptMode::from_i32(form.get_mode()),
        prompt_text: form.get_prompt_text().to_string(),
        window_title: form.get_window_title().to_string(),
        ok_button_text: form.get_ok_button_text().to_string(),
        min_value: form.get_min_value(),
        max_value: form.get_max_value(),
        // Parseable text (incl. `1,000`) wins over the widget int,
        // which only syncs for plain-float text (U2).
        int_value: parsed.unwrap_or_else(|| form.get_int_value()),
        int_text: int_text.to_string(),
        string_value: form.get_string_value().to_string(),
        select_all_on_focus: form.get_select_all_on_focus(),
        zero_is_sentinel,
    }
}

/// Wrapped-line estimate for the prompt label: the 268px label
/// width at the 11px font is ~42 chars per line (deliberately
/// conservative, so the estimate errs tall).
const PROMPT_CHARS_PER_LINE: usize = 42;
const PROMPT_LINE_PX: i32 = 15;
/// Prompt-label lines shown before the label is elided; the
/// dialog grows by one line height per extra label line up to
/// this cap.
const MAX_PROMPT_LABEL_LINES: usize = 6;

/// Estimated wrapped line count of `text`, counting explicit
/// newlines (CRLF counts once). Stops as soon as the count
/// exceeds `cap`, so the scan is bounded however large `text`
/// is — playback prompt text is macro-controlled.
fn prompt_wrapped_lines_capped(text: &str, cap: usize) -> usize {
    let mut completed: usize = 0;
    let mut segment_chars: usize = 0;
    let mut pending_cr = false;
    for c in text.chars() {
        if c == '\n' {
            completed += segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1);
            segment_chars = 0;
            pending_cr = false;
            if completed + 1 > cap {
                return completed + 1;
            }
        } else if c == '\r' {
            if pending_cr {
                segment_chars += 1;
            }
            pending_cr = true;
            if completed + (segment_chars + 1).div_ceil(PROMPT_CHARS_PER_LINE).max(1) > cap {
                return cap + 1;
            }
        } else {
            if pending_cr {
                segment_chars += 1;
                pending_cr = false;
            }
            segment_chars += 1;
            if completed + segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1) > cap {
                return cap + 1;
            }
        }
    }
    completed + segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1)
}

/// Longest prefix of `text` estimated to wrap within `budget`
/// lines. Scans only until the budget is exceeded.
fn prompt_take_prefix_lines(text: &str, budget: usize) -> &str {
    let mut completed: usize = 0;
    let mut segment_chars: usize = 0;
    let mut pending_cr = false;
    let mut safe_end = 0;
    for (idx, c) in text.char_indices() {
        if c == '\n' {
            completed += segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1);
            segment_chars = 0;
            pending_cr = false;
            if completed + 1 > budget {
                break;
            }
        } else if c == '\r' {
            if pending_cr {
                segment_chars += 1;
            }
            pending_cr = true;
            if completed + (segment_chars + 1).div_ceil(PROMPT_CHARS_PER_LINE).max(1) > budget {
                break;
            }
        } else {
            if pending_cr {
                segment_chars += 1;
                pending_cr = false;
            }
            segment_chars += 1;
            if completed + segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1) > budget {
                break;
            }
        }
        safe_end = idx + c.len_utf8();
    }
    &text[..safe_end]
}

/// Longest suffix of `text` estimated to wrap within `budget`
/// lines. Scans backwards only until the budget is exceeded.
fn prompt_take_suffix_lines(text: &str, budget: usize) -> &str {
    let mut completed: usize = 0;
    let mut segment_chars: usize = 0;
    let mut after_newline = false;
    let mut safe_start = text.len();
    for (idx, c) in text.char_indices().rev() {
        if c == '\n' {
            completed += segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1);
            segment_chars = 0;
            after_newline = true;
            if completed + 1 > budget {
                break;
            }
        } else if c == '\r' && after_newline {
            after_newline = false;
        } else {
            after_newline = false;
            segment_chars += 1;
            if completed + segment_chars.div_ceil(PROMPT_CHARS_PER_LINE).max(1) > budget {
                break;
            }
        }
        safe_start = idx;
    }
    &text[safe_start..]
}

/// Display label for the prompt form. The label used to be a
/// single unwrapped `Text` in the fixed 292px dialog, so a long
/// macro-authored REPEAT / SET CLIPBOARD prompt text (and even
/// the built-in Find label) clipped silently at the dialog edge
/// or overlapped the input field when multiline. Now the label
/// wraps and the dialog grows (see [`prompt_label_height_px`]),
/// and a label still too long for [`MAX_PROMPT_LABEL_LINES`]
/// lines is elided in the middle — head and tail (where the
/// actual question usually sits) kept, marked with an ellipsis
/// on its own line — so the cut is explicit, never silent.
/// Display only: the spec's verbatim text and the answer
/// semantics are untouched.
fn bounded_prompt_label(text: &str) -> String {
    if prompt_wrapped_lines_capped(text, MAX_PROMPT_LABEL_LINES) <= MAX_PROMPT_LABEL_LINES {
        return text.to_string();
    }
    // The line-budget cuts land on char counts, so either can
    // split a grapheme cluster; pull the head back / push the
    // tail forward to a cluster boundary (budgets unchanged —
    // the partial cluster drops whole).
    let head_slice = prompt_take_prefix_lines(text, 3);
    let head = openrecorder_app::grapheme_safe_head(text, head_slice.chars().count())
        .trim_end_matches(['\r', '\n']);
    let tail_slice = prompt_take_suffix_lines(text, 2);
    let tail = openrecorder_app::grapheme_safe_tail(text, text.len() - tail_slice.len())
        .trim_start_matches(['\r', '\n']);
    match (head.is_empty(), tail.is_empty()) {
        (false, false) => format!("{head}\n\u{2026}\n{tail}"),
        (false, true) => format!("{head}\n\u{2026}"),
        (true, false) => format!("\u{2026}\n{tail}"),
        (true, true) => "\u{2026}".to_string(),
    }
}

/// Height in px of the prompt-label area showing `display_label`
/// (already bounded by [`bounded_prompt_label`]): one line for a
/// short label, growing per wrapped line to the cap. The
/// `.slint` side shifts the input field and OK button down by
/// the excess over one line and grows the dialog by the same
/// amount.
fn prompt_label_height_px(display_label: &str) -> i32 {
    let lines = prompt_wrapped_lines_capped(display_label, MAX_PROMPT_LABEL_LINES)
        .min(MAX_PROMPT_LABEL_LINES)
        .max(1);
    lines as i32 * PROMPT_LINE_PX
}

/// Push a spec into a fresh form (`PromptForm_Shown` visibility rules are
/// in the `.slint`).
pub fn apply_prompt_spec_to_form(spec: &PromptSpec, form: &PromptForm) {
    form.set_mode(spec.mode.to_i32());
    // Display label/title are bounded renderings of the verbatim
    // spec text (see `bounded_prompt_label`); an explicit
    // window title still wins in the `.slint`, and the read-back
    // spec keeps the explicit title untouched.
    let display_label = bounded_prompt_label(&spec.prompt_text);
    form.set_label_height(prompt_label_height_px(&display_label) as f32);
    form.set_prompt_text(display_label.into());
    form.set_prompt_title(crate::dialog_text::bounded_message_title(&spec.prompt_text).into());
    form.set_window_title(spec.window_title.as_str().into());
    form.set_ok_button_text(spec.ok_button_text.as_str().into());
    form.set_min_value(spec.min_value);
    form.set_max_value(spec.max_value);
    form.set_int_value(spec.int_value);
    form.set_int_value_text(spec.int_value.to_string().into());
    form.set_string_value(spec.string_value.as_str().into());
    form.set_select_all_on_focus(spec.select_all_on_focus);
}

/// Replace the selection `[anchor, cursor)` (UTF-8 byte offsets,
/// either order) with a newline — the WinForms Ctrl+Enter edit in a
/// multiline `AcceptsReturn=false` field. Offsets are clamped to
/// the text and snapped down to char boundaries so a stale offset
/// can never split a character or panic. Returns the new text and
/// the caret byte offset just after the inserted newline.
pub fn insert_newline_at_selection(text: &str, anchor: i32, cursor: i32) -> (String, i32) {
    let snap = |offset: i32| {
        let mut at = offset.clamp(0, text.len() as i32) as usize;
        while at > 0 && !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let (start, end) = {
        let (a, c) = (snap(anchor), snap(cursor));
        (a.min(c), a.max(c))
    };
    let mut out = String::with_capacity(text.len() + 1);
    out.push_str(&text[..start]);
    out.push('\n');
    out.push_str(&text[end..]);
    (out, (start + 1) as i32)
}

/// Wire `PromptForm`'s Ctrl+Enter newline request (StringMultiLine
/// mode only — the `.slint` guards the mode, this re-checks it so a
/// stray request can never splice the single-line value).
pub fn wire_prompt_ctrl_enter(form: &PromptForm) {
    use slint::ComponentHandle as _;
    let weak = form.as_weak();
    form.on_insert_newline(move |anchor, cursor| {
        let Some(f) = weak.upgrade() else {
            return;
        };
        if f.get_mode() != PromptMode::StringMultiLine.to_i32() {
            return;
        }
        let (text, caret) =
            insert_newline_at_selection(&f.get_string_value(), anchor, cursor);
        f.set_string_value(text.into());
        f.invoke_set_text_selection(caret, caret);
    });
}

// ===========================================================================
// ScheduleForm (425x248) — scheduled-task data contract (no engine types)
// ===========================================================================

/// `frequency` radio index: 0=Daily 1=Weekly 2=Monthly 3=One time 4=Every.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleFrequency {
    Daily,
    Weekly,
    Monthly,
    OneTime,
    Every,
}

impl ScheduleFrequency {
    fn to_i32(self) -> i32 {
        match self {
            Self::Daily => 0,
            Self::Weekly => 1,
            Self::Monthly => 2,
            Self::OneTime => 3,
            Self::Every => 4,
        }
    }

    fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Daily,
            1 => Self::Weekly,
            2 => Self::Monthly,
            4 => Self::Every,
            _ => Self::OneTime,
        }
    }
}

/// `dateTimePicker1` value — `CustomFormat "yyyy-MM-dd  HH:mm"` (the specified
/// format string literally contains TWO spaces between date and time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstRunDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

impl FirstRunDateTime {
    /// Parse `"yyyy-MM-dd  HH:mm"` (one or more whitespace chars accepted
    /// between the date and time parts).
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split_whitespace();
        let date = parts.next()?;
        let time = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let mut d = date.split('-');
        let (y, m, day) = (d.next()?, d.next()?, d.next()?);
        if d.next().is_some() {
            return None;
        }
        let mut t = time.split(':');
        let (h, min) = (t.next()?, t.next()?);
        if t.next().is_some() {
            return None;
        }
        // Components are the picker's fixed-width digit segments:
        // Rust's integer parse also accepts a leading '+' (and any
        // zero-padding width), so "+2024-+1-+1 +9:+5" and
        // "02024-001-001 009:005" used to parse and then silently
        // re-format to a different string. Require plain digits —
        // 4 for the year, 1-2 for the rest (single-digit typed
        // segments stay tolerated).
        fn digits(s: &str, max: usize) -> Option<u32> {
            if s.is_empty() || s.len() > max || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()
        }
        if y.len() != 4 {
            return None;
        }
        let year = digits(y, 4)? as i32;
        let month = digits(m, 2)?;
        let day = digits(day, 2)?;
        let hour = digits(h, 2)?;
        let minute = digits(min, 2)?;
        let dt = Self {
            year,
            month,
            day,
            hour,
            minute,
        };
        dt.is_valid().then_some(dt)
    }

    /// Format exactly like `dateTimePicker1.Value.ToString("yyyy-MM-dd  HH:mm")`.
    pub fn format(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}  {:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute
        )
    }

    pub fn is_valid(&self) -> bool {
        // `dateTimePicker1` leaves MinDate/MaxDate at the defaults:
        // 1753-01-01 .. 9998-12-31.
        (1753..=9998).contains(&self.year)
            && (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
            && self.hour <= 23
            && self.minute <= 59
    }

    /// `DateTimePicker` default — current local date/time.
    pub fn now() -> Self {
        // `DateTimePicker.Value` defaults to local `DateTime.Now`.
        let now = chrono::Local::now().naive_local();
        Self {
            year: now.year(),
            month: now.month(),
            day: now.day(),
            hour: now.hour(),
            minute: now.minute(),
        }
    }

    /// `DayOfWeek` as `DayName` expects it (0=Sunday..6=Saturday).
    /// Test-only — production schedule code doesn't need the weekday.
    #[cfg(test)]
    fn day_of_week(&self) -> u32 {
        // 1970-01-01 was a Thursday (4).
        let days = days_from_civil(self.year, self.month, self.day);
        ((days + 4).rem_euclid(7)) as u32
    }
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
#[cfg(test)]
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// `ScheduleForm`'s editable state — the five frequency choices plus the
/// Every-interval nudges and the first-run timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleSpec {
    pub frequency: ScheduleFrequency,
    /// `hours` NumericUpDown (0..=23, "hr").
    pub hours: i32,
    /// `minutes` NumericUpDown (0..=59, "min"). Zero is allowed so
    /// exact-hour intervals ("every 2 hours") are expressible — the
    /// store's `IntervalMinutes` defaults to 0 and every backend
    /// handles it; [`ScheduleDraft::to_spec`] rejects a zero TOTAL
    /// interval instead.
    pub minutes: i32,
    pub first_run: FirstRunDateTime,
}

impl ScheduleSpec {
    /// Designer defaults: One time, 0 hr, 1 min, picker = now.
    pub fn new() -> Self {
        Self {
            frequency: ScheduleFrequency::OneTime,
            hours: 0,
            minutes: 1,
            first_run: FirstRunDateTime::now(),
        }
    }

    /// `btnOK_Click` gate: the specified menu only opens the form for a saved
    /// file, but the dialog itself never checked — we expose the check so
    /// headless callers can enforce "requires saved file" uniformly.
    pub fn validate(&self, macro_file_path: &std::path::Path) -> Result<(), ScheduleError> {
        // A non-UTF-8 path is a real macro file, not a missing
        // one: only an empty / whitespace-only spelling fails.
        if macro_file_path.as_os_str().is_empty()
            || macro_file_path
                .to_str()
                .is_some_and(|text| text.trim().is_empty())
        {
            return Err(ScheduleError::MissingMacroFile);
        }
        if !self.first_run.is_valid() {
            return Err(ScheduleError::InvalidFirstRun);
        }
        Ok(())
    }

    /// Whether this is a one-time pick in a minute that has
    /// already passed, judged at the picker's minute precision
    /// against `now` (also minute precision). The backends roll
    /// a past one-time boundary forward to about a minute from
    /// registration, so an explicitly past pick (a wrong
    /// day/month, or reopening an entry that already fired and
    /// clicking OK unchanged) runs the macro almost immediately
    /// instead of at the picked time — the shell confirms first
    /// instead of closing as if the picked time were honoured.
    /// The current minute is NOT past: the picker defaults to
    /// now, and OK within that minute is the ordinary
    /// run-right-away path. Recurring frequencies are exempt:
    /// a past first-run there is the normal start boundary and
    /// the next matching slot is in the future.
    pub fn onetime_pick_is_past(&self, now: FirstRunDateTime) -> bool {
        if self.frequency != ScheduleFrequency::OneTime {
            return false;
        }
        let key = |dt: FirstRunDateTime| (dt.year, dt.month, dt.day, dt.hour, dt.minute);
        key(self.first_run) < key(now)
    }

    /// Rebuild the dialog state from a stored entry so reopening
    /// the scheduler for an already-scheduled macro EDITS that
    /// schedule instead of silently resetting every field to the
    /// fresh-dialog defaults (One time / now / 0h1m) and overwriting
    /// the stored entry on OK. Backend-relevant fields round-trip:
    /// frequency, wall-clock time, interval, and — via the
    /// first-run date — the Weekly day-of-week / Monthly
    /// day-of-month / OneTime date. A hand-edited entry whose
    /// `DayOfWeek`/`DayOfMonth` disagrees with its `FirstRun` date
    /// keeps the explicit day fields (the date is shifted FORWARD
    /// to the first matching day on/after the stored date),
    /// because those are what the backends fire on — and the
    /// stored date is the start boundary they gate on, so
    /// shifting backward to a matching day before it would let
    /// an unchanged OK fire a week/month earlier than the stored
    /// entry ever would. The forward date is exactly the stored
    /// entry's first firing day. An
    /// unparseable `FirstRun` falls back to today's date with the
    /// stored time (recurring entries only use it as a start
    /// boundary, so the next firing is unchanged).
    ///
    /// Crafted store values the dialog cannot represent must not
    /// prefill as a plausible-but-different schedule that an
    /// unchanged OK then silently installs:
    /// - Weekly with `DayOfWeek` outside 0..=6 fires EVERY day on
    ///   every backend (the all-days fallback), so it prefills as
    ///   Daily — the same cadence — not as Sunday.
    /// - The interval is normalized by its backend-effective
    ///   total: 0h90m prefills 1h30m, not 0h59m. A total past
    ///   the dialog domain (23h59m) — where the backends
    ///   themselves diverge (clamp, error, or a multi-day
    ///   interval) — a zero total, and any negative operand
    ///   (refused by the backends even when the other operand
    ///   would make the total positive) all stay 0h0m so OK
    ///   validation prompts the user instead of silently
    ///   rewriting the cadence or installing a refused entry.
    /// - A `FirstRun` the backends accept but the picker
    ///   cannot show (year 9999, or a OneTime pick before
    ///   1753) clamps to the nearest picker bound instead of
    ///   today: the far-future boundary stays far-future, and
    ///   the ancient OneTime pick stays in the past, where the
    ///   OK path's past-pick confirmation fires. A recurring
    ///   boundary before 1753 keeps the today fallback above
    ///   (already past either way, so the next firing is the
    ///   same). A `FirstRun` plainly stating a date that does
    ///   not exist is refused by the backends and never fires,
    ///   so it prefills the far picker bound — visibly not a
    ///   real pick — instead of today, which an unchanged OK
    ///   would install as a running schedule.
    pub fn from_entry(entry: &openrecorder_app::scheduler::ScheduledMacro) -> Self {
        use openrecorder_app::scheduler::Frequency as F;
        let mut frequency = match entry.frequency {
            F::Daily => ScheduleFrequency::Daily,
            F::Weekly => ScheduleFrequency::Weekly,
            F::Monthly => ScheduleFrequency::Monthly,
            F::OneTime => ScheduleFrequency::OneTime,
            F::Hourly => ScheduleFrequency::Every,
        };
        if frequency == ScheduleFrequency::Weekly && !(0..=6).contains(&entry.day_of_week) {
            frequency = ScheduleFrequency::Daily;
        }
        let (hour, minute) = openrecorder_app::scheduler::parse_time(&entry.time);
        let today = FirstRunDateTime::now();
        let mut date = match parse_first_run_date(&entry.first_run) {
            Some(date) => date,
            // Refused by the backends, never fires (see
            // above): the far picker bound, never today. The
            // Weekly/Monthly day alignment below keeps the
            // stored day fields at that bound.
            None if openrecorder_app::scheduler::first_run_states_invalid_date(
                &entry.first_run,
            ) =>
            {
                (9998, 12, 31)
            }
            None => {
                // Backend-parseable but outside the picker range
                // (see above); unparseable keeps the today
                // fallback, matching the backend's no-boundary
                // behaviour as closely as the picker can show.
                match openrecorder_app::scheduler::first_run_local_date(&entry.first_run) {
                    // Day clamped too: a leap-day pick clamped
                    // into a non-leap bound year (1752-02-29 ->
                    // 1753) must stay a real date.
                    Some((year, month, day)) if year > 9998 => {
                        (9998, month, day.min(days_in_month(9998, month)))
                    }
                    Some((year, month, day))
                        if year < 1753 && frequency == ScheduleFrequency::OneTime =>
                    {
                        (1753, month, day.min(days_in_month(1753, month)))
                    }
                    _ => (today.year, today.month, today.day),
                }
            }
        };
        match frequency {
            ScheduleFrequency::Weekly => {
                let target = entry.day_of_week;
                if let Some(d) = chrono::NaiveDate::from_ymd_opt(date.0, date.1, date.2) {
                    let current = d.weekday().num_days_from_sunday() as i32;
                    // Forward to the next matching weekday (see
                    // the doc above): a backward shift would
                    // lower the start boundary below the stored
                    // one and fire a week early on unchanged OK.
                    let delta = (target - current).rem_euclid(7);
                    let mut shifted = d + chrono::Duration::days(i64::from(delta));
                    // Keep the shifted date inside the picker
                    // range: a stored date in the last days of
                    // 9998 can shift past it, and the resulting
                    // invalid spec prefills as today in the form.
                    // A whole week keeps the weekday (the field
                    // the backends fire on); the boundary move is
                    // unavoidable there — the picker cannot show
                    // the first firing day at all.
                    if shifted.year() > 9998 {
                        shifted -= chrono::Duration::days(7);
                    }
                    date = (shifted.year(), shifted.month(), shifted.day());
                }
            }
            ScheduleFrequency::Monthly => {
                let dom = entry.day_of_month.clamp(1, 31) as u32;
                // Advance to the first month whose `dom` is a
                // real day on/after the stored date (e.g. day 31
                // stored against a February first-run, or day 15
                // stored against Feb 20 — that month's 15th is
                // before the start boundary, so the first firing
                // is Mar 15; prefilling Feb 15 would lower the
                // boundary and fire a month early on unchanged
                // OK).
                let (mut y, mut m) = (date.0, date.1);
                for _ in 0..24 {
                    if dom <= days_in_month(y, m) && ((y, m) != (date.0, date.1) || dom >= date.2) {
                        break;
                    }
                    m += 1;
                    if m > 12 {
                        m = 1;
                        y += 1;
                    }
                }
                // Stored in Dec 9998 with `dom` already past:
                // the first firing day is in 9999, which the
                // picker cannot show. Fall back to that day in
                // Dec 9998 (every `dom` fits December) so the
                // spec stays valid with the right day-of-month.
                date = if y > 9998 {
                    (9998, 12, dom)
                } else {
                    (y, m, dom)
                };
            }
            _ => {}
        }
        // Backend-effective interval total (see the doc above):
        // exact h/m split inside the dialog domain, else 0h0m
        // so OK validation prompts instead of clamping to a
        // different cadence. A negative operand is refused by
        // the backends outright, so it prompts too rather than
        // clamping at 0 into a cadence that would install.
        // i64 math: crafted i32::MAX operands must not wrap
        // into a small total.
        let total_minutes =
            i64::from(entry.interval_hours.max(0)) * 60 + i64::from(entry.interval_minutes.max(0));
        let (hours, minutes) = if entry.interval_hours >= 0
            && entry.interval_minutes >= 0
            && (1..=23 * 60 + 59).contains(&total_minutes)
        {
            ((total_minutes / 60) as i32, (total_minutes % 60) as i32)
        } else {
            (0, 0)
        };
        Self {
            frequency,
            hours,
            minutes,
            first_run: FirstRunDateTime {
                year: date.0,
                month: date.1,
                day: date.2,
                hour: hour.clamp(0, 23) as u32,
                minute: minute.clamp(0, 59) as u32,
            },
        }
    }
}

impl Default for ScheduleSpec {
    fn default() -> Self {
        Self::new()
    }
}

/// Local date of a stored `FirstRun`, or `None` when it
/// doesn't carry a valid picker-range date. Parsed through
/// the app scheduler's own `FirstRun` parser, not by slicing
/// the date text off the string: a zone-offset form converts
/// to local time there, and when that conversion crosses
/// midnight the naive slice prefilled the following day, so
/// an unchanged OK silently moved the schedule a day later
/// than the boundary the backends fire on.
fn parse_first_run_date(text: &str) -> Option<(i32, u32, u32)> {
    let (year, month, day) = openrecorder_app::scheduler::first_run_local_date(text)?;
    let dt = FirstRunDateTime {
        year,
        month,
        day,
        hour: 0,
        minute: 0,
    };
    dt.is_valid().then_some((year, month, day))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleError {
    /// Dialog shown without a saved `.mcr` (menu guards this upstream).
    MissingMacroFile,
    /// Every-interval spin text didn't parse (U2); payload names the
    /// field. Only validated in Every mode, where the fields are
    /// enabled.
    InvalidNumber(&'static str),
    /// The schedule draft's first-run text did not parse as
    /// `"yyyy-MM-dd  HH:mm"` — reachable through the picker UI when the
    /// user types an invalid/cleared date and commits with Enter/OK
    /// before the picker's own commit runs (see
    /// [`resolve_first_run_text`]); the shell keeps the dialog open.
    InvalidFirstRun,
    /// Every-interval total is zero (0 hr 0 min) — not a schedule;
    /// registering it would floor to a degenerate every-minute
    /// task on the backends. The shell keeps the dialog open.
    InvalidInterval,
}

/// User-facing detail for a schedule validation failure — the one
/// wording both OK-path rejections show (draft parse in the shell
/// and the final `ScheduleSpec::validate` gate in
/// `create_scheduled_task`), so neither can drift into a silent
/// close that looks like success.
pub fn schedule_error_detail(e: ScheduleError) -> String {
    match e {
        ScheduleError::MissingMacroFile => "no macro file selected".to_string(),
        ScheduleError::InvalidFirstRun => "first run must be yyyy-MM-dd  HH:mm".to_string(),
        ScheduleError::InvalidNumber(field) => format!("Invalid number in \"{field}\"."),
        ScheduleError::InvalidInterval => "The interval must be at least 1 minute.".to_string(),
    }
}

/// Form-facing draft: `first_run` stays text at the Rust boundary (the
/// `.slint` `WinDateTimePicker` speaks y/m/d/h/m ints — Slint can't parse
/// the CustomFormat string); convert with [`ScheduleDraft::to_spec`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleDraft {
    pub frequency: ScheduleFrequency,
    pub hours: i32,
    pub minutes: i32,
    /// Verbatim Every-interval spin texts (U2) — parsed in `to_spec`.
    pub hours_text: String,
    pub minutes_text: String,
    /// `dateTimePicker1.Value` as `"yyyy-MM-dd  HH:mm"`.
    pub first_run_text: String,
    pub macro_file_path: String,
}

impl ScheduleDraft {
    pub fn from_spec(spec: &ScheduleSpec, macro_file_path: &str) -> Self {
        Self {
            frequency: spec.frequency,
            hours: spec.hours,
            minutes: spec.minutes,
            hours_text: spec.hours.to_string(),
            minutes_text: spec.minutes.to_string(),
            first_run_text: spec.first_run.format(),
            macro_file_path: macro_file_path.to_string(),
        }
    }

    /// Parse + range-check into a [`ScheduleSpec`].
    pub fn to_spec(&self) -> Result<ScheduleSpec, ScheduleError> {
        let first_run =
            FirstRunDateTime::parse(&self.first_run_text).ok_or(ScheduleError::InvalidFirstRun)?;
        // Hours/minutes fields are enabled only in Every mode;
        // validate their text only there so a stale invalid text
        // can't wedge OK in other modes (E4 principle).
        let (hours, minutes) = if self.frequency == ScheduleFrequency::Every {
            // A negative or sub-1 fraction in either field must
            // reject, not clamp/truncate to 0 and silently shorten
            // the interval ("-5" hours + 1 minute ran every
            // minute).
            let hours = parse_spin_text_zero_is_value(&self.hours_text, 23)
                .ok_or(ScheduleError::InvalidNumber("Hours"))?;
            // Minutes may be 0 (exact-hour interval); only a zero
            // TOTAL is invalid.
            let minutes = parse_spin_text_zero_is_value(&self.minutes_text, 59)
                .ok_or(ScheduleError::InvalidNumber("Minutes"))?;
            if hours == 0 && minutes == 0 {
                return Err(ScheduleError::InvalidInterval);
            }
            (hours, minutes)
        } else {
            (self.hours.clamp(0, 23), self.minutes.clamp(0, 59))
        };
        Ok(ScheduleSpec {
            frequency: self.frequency,
            hours,
            minutes,
            first_run,
        })
    }
}

// ---- Slint wrappers -------------------------------------------------------

/// Which text the OK path must validate: the picker's pending edit
/// buffer, verbatim. The buffer resyncs to the canonical value text
/// whenever the value properties change while unfocused, so an
/// untouched field reads back exactly `value.format()`; anything else
/// is text the user typed that has not committed yet. That pending
/// text must win over the value properties: `DialogKeyScope`'s
/// capture-phase Enter fires `ok()` before the picker's `accepted`
/// commit can run, so reading the value properties here would
/// silently schedule the OLD date and discard the typed one (and a
/// typed invalid/cleared date would silently schedule the old date
/// instead of failing validation). [`ScheduleDraft::to_spec`]
/// rejects unparseable pending text and the shell keeps the dialog
/// open with a warning.
pub fn resolve_first_run_text(edit_text: &str) -> String {
    edit_text.to_string()
}

/// Picker focus-loss/Enter commit: the value to write into the
/// picker's y/m/d/h/m properties, or `None` when the typed text
/// does not parse. On `None` the caller must leave the edit buffer
/// exactly as typed — restoring the old canonical text there would
/// defeat [`resolve_first_run_text`]: pressing OK with the mouse
/// moves focus to the button first, so this commit runs before the
/// OK click, and a restored buffer would make that click silently
/// schedule the OLD date and close instead of failing validation
/// like the Enter path. Keeping the typed text visible also lets
/// the user see and fix what they entered; picking a calendar day
/// or refocusing the field resyncs the buffer from the value.
pub fn first_run_commit_value(edit_text: &str) -> Option<FirstRunDateTime> {
    FirstRunDateTime::parse(edit_text)
}

pub fn schedule_draft_from_form(form: &ScheduleForm) -> ScheduleDraft {
    ScheduleDraft {
        frequency: ScheduleFrequency::from_i32(form.get_frequency()),
        hours: form.get_hours(),
        minutes: form.get_minutes(),
        hours_text: form.get_hours_text().to_string(),
        minutes_text: form.get_minutes_text().to_string(),
        first_run_text: resolve_first_run_text(form.get_first_run_edit_text().as_ref()),
        macro_file_path: form.get_macro_file_path().to_string(),
    }
}

pub fn apply_schedule_draft_to_form(draft: &ScheduleDraft, form: &ScheduleForm) {
    form.set_frequency(draft.frequency.to_i32());
    form.set_hours(draft.hours);
    form.set_hours_text(draft.hours.to_string().into());
    form.set_minutes(draft.minutes);
    form.set_minutes_text(draft.minutes.to_string().into());
    // C# assigns `dateTimePicker1.Value` directly; the .slint picker takes
    // the same y/m/d/h/m parts, so parse the draft text here. Draft text
    // is always `format()` output, but fall back to `now()` (the specified
    // default) rather than push an invalid date into the picker.
    let dt = FirstRunDateTime::parse(&draft.first_run_text).unwrap_or_else(FirstRunDateTime::now);
    form.set_first_run_year(dt.year);
    form.set_first_run_month(dt.month as i32);
    form.set_first_run_day(dt.day as i32);
    form.set_first_run_hour(dt.hour as i32);
    form.set_first_run_minute(dt.minute as i32);
    // The picker's calendar highlights "today"; Slint has no clock, so
    // pass the local date in (date part of `FirstRunDateTime::now()`).
    let today = FirstRunDateTime::now();
    form.set_today_year(today.year);
    form.set_today_month(today.month as i32);
    form.set_today_day(today.day as i32);
    form.set_macro_file_path(draft.macro_file_path.as_str().into());
}

// ===========================================================================
// WelcomeForm (386x137) — startup screen
// ===========================================================================

/// What the user did before the dialog closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WelcomeAction {
    /// `btnRecord` — start recording a new macro.
    Record,
    /// `listRecent` pick — open this `.mcr` (dialog already closed in C#).
    OpenRecent(PathBuf),
    /// `btnClose` / window close.
    Closed,
}

/// Welcome screen state: recent list (capped at 5 like `RecentFiles`) plus
/// the "Don't show this at startup" checkbox.
#[derive(Debug, Clone, PartialEq)]
pub struct WelcomeDraft {
    pub recent_files: Vec<PathBuf>,
    pub disable_startup: bool,
}

impl WelcomeDraft {
    /// `WelcomeForm_Load`: seed from the recent-files store (already in
    /// menu order); the "none found" disabled row is view-side.
    pub fn from_recent_files(files: &[PathBuf]) -> Self {
        Self {
            recent_files: files.iter().take(MAX_RECENT_FILES).cloned().collect(),
            disable_startup: false,
        }
    }

    /// `WelcomeForm_FormClosed`: `Settings.DisableStartupScreen =
    /// cbDisable.Checked` — written on EVERY close path.
    pub fn commit_disable_startup(&self, settings: &mut Settings) {
        settings.disable_startup_screen = self.disable_startup;
    }
}

// ---- Slint wrappers -------------------------------------------------------

pub fn welcome_draft_from_form(form: &WelcomeForm) -> WelcomeDraft {
    // The form model carries display spellings only; the
    // verbatim entries live in the draft the shell seeded
    // (a non-UTF-8 path cannot ride the string model), so
    // this reads back display forms for callers that only
    // need the list shape.
    let recent_files = form
        .get_recent_files()
        .iter()
        .map(|s| PathBuf::from(s.as_str()))
        .collect();
    WelcomeDraft {
        recent_files,
        disable_startup: form.get_disable_startup(),
    }
}

pub fn apply_welcome_draft_to_form(draft: &WelcomeDraft, form: &WelcomeForm) {
    // Display spellings only: the verbatim entries stay in
    // the draft (picking emits the row index, never a string
    // a non-UTF-8 path cannot survive).
    form.set_recent_files(ModelRc::new(VecModel::from(
        draft
            .recent_files
            .iter()
            .map(|f| SharedString::from(f.to_string_lossy().as_ref()))
            .collect::<Vec<_>>(),
    )));
    // Bounded escaped display labels parallel to the entries.
    form.set_recent_file_labels(ModelRc::new(VecModel::from(
        draft
            .recent_files
            .iter()
            .map(|f| {
                SharedString::from(
                    crate::dialog_text::bounded_title_path_line(&f.to_string_lossy()).as_str(),
                )
            })
            .collect::<Vec<_>>(),
    )));
    form.set_disable_startup(draft.disable_startup);
}

// ===========================================================================
// AboutForm (379x198) — license-state driven
// ===========================================================================

/// `lblVersion` — the designer placeholder is `"2.2.2.2"` but the specified
/// ctor overwrites it with `Assembly.GetExecutingAssembly().GetName()
/// .Version`, so the runtime text is the assembly version, not the
/// designer value. Derived from the workspace package version (the
/// same source `--version` prints) with a trailing `.0` build field,
/// so a version bump cannot leave About showing a stale release.
pub fn about_version_text() -> String {
    version_text_for(env!("CARGO_PKG_VERSION"))
}

/// Four-field numeric version text for a Cargo package version:
/// the numeric core (`major.minor.patch`) plus a trailing `.0`.
/// Prerelease/build-metadata suffixes (`0.2.0-beta.1`, `1.0.0+build`)
/// are dropped — appending `.0` verbatim rendered the nonsense
/// `0.2.0-beta.1.0` in About and disagreed with the VS_VERSIONINFO
/// fixed fields, whose WORD components also clamp at 65535 here so
/// an oversized component cannot bleed into its neighbour. The two
/// `build.rs` copies of this algorithm must stay in step (guarded
/// by `exe_version_info_derives_from_package_version`).
pub fn version_text_for(pkg_version: &str) -> String {
    let core = pkg_version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core
        .split('.')
        .map(|n| n.parse::<u64>().unwrap_or(0).min(0xFFFF));
    format!(
        "{}.{}.{}.0",
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0)
    )
}
/// `lblDescription` when `VerifySerialNumber() != OK`.
pub const ABOUT_UNREGISTERED_TEXT: &str = "UNREGISTERED";

/// `AboutForm` ctor: `VerifySerialNumber() == OK` ->
/// `"Registered to: \n" + UserName`, else `"UNREGISTERED"`. The name
/// goes through [`display_registered_user`] here, at the
/// rendering boundary, because not every caller sanitises first:
/// the shell passes the stored name straight to `load_about_form`.
pub fn about_description_text(registered_user: Option<&str>) -> String {
    match registered_user {
        Some(user) => format!("Registered to: \n{}", display_registered_user(user)),
        None => ABOUT_UNREGISTERED_TEXT.to_string(),
    }
}

/// Load the form: version + description
/// (`"Registered to: \n{user}"` when licensed, else `"UNREGISTERED"`).
pub fn load_about_form(form: &AboutForm, registered_user: Option<&str>) {
    form.set_version_text(about_version_text().as_str().into());
    form.set_description_text(about_description_text(registered_user).as_str().into());
}

// ===========================================================================
// TrialForm (305x217) — license-state driven
// ===========================================================================

/// `GetTrialDaysLeft(40)` argument — the trial length.
pub const TRIAL_LENGTH_DAYS: i32 = 40;
/// `btnPurchase` URL (`Process.Start`).
pub const TRIAL_PURCHASE_URL: &str = "https://github.com/quangdang46/open-macro-recorder";
/// `btnRegister` upgrade URL (only reachable when Register() == Expired).
pub const TRIAL_UPGRADE_URL: &str = "https://github.com/quangdang46/open-macro-recorder/releases";

/// KeyGen `VerifyResult` mapped for the UI. Real verification lives in
/// `crate::licensing::LicenseState` (engine `license` module); this enum
/// is the UI-facing shape (`NotRegistered` = nothing stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LicenseVerify {
    Ok,
    NotRegistered,
    Expired,
    Invalid,
}

/// The caption/state block `TrialForm`'s ctor computes from the license
/// checker.
#[derive(Debug, Clone, PartialEq)]
pub struct TrialView {
    /// Appended to `lblTitle` (" You have N trial days left.").
    pub trial_note: String,
    pub show_serial_expired: bool,
    pub show_trial_expired: bool,
    /// `btnEvaluate.Enabled` (also disabled by `DisableEvaluateBtn`).
    pub evaluate_enabled: bool,
}

/// Port of the `TrialForm` ctor branch logic: serial-expired caption,
/// trial-expired caption, else " You have N trial days left."
pub fn trial_view(days_left: i32, serial_verify_expired: bool) -> TrialView {
    if serial_verify_expired {
        TrialView {
            trial_note: String::new(),
            show_serial_expired: true,
            show_trial_expired: false,
            evaluate_enabled: false,
        }
    } else if days_left <= 0 {
        TrialView {
            trial_note: String::new(),
            show_serial_expired: false,
            show_trial_expired: true,
            evaluate_enabled: false,
        }
    } else {
        TrialView {
            trial_note: format!(" You have {days_left} trial days left."),
            show_serial_expired: false,
            show_trial_expired: false,
            evaluate_enabled: true,
        }
    }
}

/// Trial/register form fields.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrialDraft {
    pub username: String,
    pub serial: String,
}

// ---- Slint wrappers -------------------------------------------------------

/// Push the computed trial view + empty fields into the form.
pub fn load_trial_form(form: &TrialForm, view: &TrialView) {
    form.set_trial_note(view.trial_note.as_str().into());
    form.set_show_serial_expired(view.show_serial_expired);
    form.set_show_trial_expired(view.show_trial_expired);
    form.set_evaluate_enabled(view.evaluate_enabled);
    form.set_username("".into());
    form.set_serial("".into());
}

pub fn trial_draft_from_form(form: &TrialForm) -> TrialDraft {
    TrialDraft {
        username: form.get_username().to_string(),
        serial: form.get_serial().to_string(),
    }
}

// ===========================================================================
// BulkEditTimeoutsForm (309x268) — ResetDelaysMode + milliseconds
// ===========================================================================

/// `ntbMilliseconds.Maximum`.
pub const BULK_MAX_MILLISECONDS: i32 = 100000;

/// Form-facing draft. `mode` is the radio index: 0=All, 1=NotLess,
/// 2=NotGreater (the `.slint` `mode` property; C# enum order is
/// All=0, NotLess=1, NotGreater=2 — same thing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkTimeoutsDraft {
    pub mode: i32,
    pub milliseconds: i32,
    /// Verbatim `ntbMilliseconds` text (U2) — parsed on OK. This is
    /// the destructive one: cleared/garbage text + "Reset all" used
    /// to silently reset every delay to the stale value.
    pub milliseconds_text: String,
}

impl BulkTimeoutsDraft {
    /// `btnOk_Click` read-back: mode from the checked radio, value from
    /// the up-down (already range-limited by the widget).
    pub fn to_result(self) -> (DelayResetMode, i32) {
        (delay_mode_from_dialog(self.mode), self.milliseconds)
    }

    /// OK-path validation (U2): parse the verbatim text; `None`
    /// keeps the dialog open instead of applying the stale value.
    /// A negative or sub-1 fraction also rejects: 0 is a
    /// deliberate "reset all to no delay" value, so clamping/
    /// truncating into it would silently zero every selected
    /// delay.
    pub fn validated_result(&self) -> Option<(DelayResetMode, i32)> {
        parse_spin_text_zero_is_value(&self.milliseconds_text, BULK_MAX_MILLISECONDS)
            .map(|ms| (delay_mode_from_dialog(self.mode), ms))
    }
}

/// Dialog radio index -> [`DelayResetMode`] (`edit_flow::bulk_set_delays`
/// argument). Out-of-range values can't occur from the radios; they map
/// to `All` defensively.
pub fn delay_mode_from_dialog(mode: i32) -> DelayResetMode {
    match mode {
        1 => DelayResetMode::NotLess,
        2 => DelayResetMode::NotGreater,
        _ => DelayResetMode::All,
    }
}

/// [`DelayResetMode`] -> dialog radio index.
pub fn delay_mode_to_dialog(mode: DelayResetMode) -> i32 {
    match mode {
        DelayResetMode::All => 0,
        DelayResetMode::NotLess => 1,
        DelayResetMode::NotGreater => 2,
    }
}

// ---- Slint wrappers -------------------------------------------------------

pub fn bulk_draft_from_form(form: &BulkEditTimeoutsForm) -> BulkTimeoutsDraft {
    BulkTimeoutsDraft {
        mode: form.get_mode(),
        milliseconds: form.get_milliseconds(),
        milliseconds_text: form.get_milliseconds_text().to_string(),
    }
}

pub fn apply_bulk_draft_to_form(draft: &BulkTimeoutsDraft, form: &BulkEditTimeoutsForm) {
    form.set_mode(draft.mode);
    let milliseconds = draft.milliseconds.clamp(0, BULK_MAX_MILLISECONDS);
    form.set_milliseconds(milliseconds);
    form.set_milliseconds_text(milliseconds.to_string().into());
}

// ===========================================================================
// ExceptionForm (643x333) — read-only error text + copy-details
// ===========================================================================

/// `btnCopy_Click`: `Clipboard.SetText(txException.Text)` then disables
/// the button (`btnCopy.Enabled = false` — hence `copy-enabled` prop).
/// Returns whether the write landed: `SetText` throws when another
/// process holds the clipboard, leaving the button enabled for a
/// retry, so a backend-known failure must not disable it either —
/// disabling anyway told the user the crash details were copied when
/// they were not, with no way to retry from the button (the same
/// report-don't-swallow rule as the editor's copy/cut).
pub fn exception_copy_details(host: &dyn PlatformHost, text: &str) -> bool {
    host.clipboard_try_set_text(text)
}

pub fn apply_exception_to_form(form: &ExceptionForm, text: &str) {
    form.set_exception_text(text.into());
    form.set_copy_enabled(true);
}

// ===========================================================================
// HotkeyBindDialog (520x400) — launcher-absent grid (display-only)
// ===========================================================================

/// One input triple for the bind grid (the specified-port dialog only *shows* the
/// rows; binding itself lives in the launcher).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBindEntry {
    /// `.mcr` path ("Macro file" column).
    pub file: String,
    /// Windows VK code ("Hotkey" column — rendered through
    /// [`redraw_text`], so vk 0/91/92 show `"None"`).
    pub vk: i32,
    /// Modifier flags Alt=1 Ctrl=2 Shift=4 Win=8 ("Modifiers" column).
    pub modifier: i32,
}

/// `Hotkey.ToString`-style modifier list for the "Modifiers" column —
/// delegates to [`crate::hotkey::modifiers_display`], the .NET [Flags]
/// `Enum.ToString` of the `Keys`-space `_modifiers` value: names joined
/// `", "` in Shift/Control/Alt/Win order (`"Shift, Control, Alt, Win"`),
/// `"None"` when empty. Display-only; the
/// port's grid never edits bindings.
pub fn modifiers_display(modifier: i32) -> String {
    hotkey_modifiers_display(modifier)
}

/// Build the `HotkeyBindRow` model: file verbatim, hotkey =
/// [`redraw_text`] — the `HotkeyControl.Redraw` chord text
/// (`_modifiers.ToString() + " + " + _hotkey.ToString()`, `"None"` for
/// vk 0/91/92) — modifiers = [`modifiers_display`].
pub fn hotkey_bind_rows(entries: &[HotkeyBindEntry]) -> Vec<HotkeyBindRow> {
    entries
        .iter()
        .map(|e| HotkeyBindRow {
            file: e.file.as_str().into(),
            hotkey: redraw_text(e.vk, e.modifier).into(),
            modifiers: modifiers_display(e.modifier).into(),
        })
        .collect()
}

// ---- Slint wrapper --------------------------------------------------------

pub fn apply_hotkey_bind_rows(form: &HotkeyBindDialog, entries: &[HotkeyBindEntry]) {
    use slint::ComponentHandle as _;
    form.set_rows(ModelRc::new(VecModel::from(hotkey_bind_rows(entries))));
    // Type-ahead by macro file (command-list / launcher / Welcome
    // idiom): printable chars within ~1s accumulate a prefix,
    // repeating one char cycles its matches, and the match becomes
    // the grid's current row scrolled into view. The rows have no
    // action — this is how a keyboard user finds one binding
    // among many instead of scrolling blind.
    let files: Vec<String> = entries.iter().map(|e| e.file.clone()).collect();
    let weak = form.as_weak();
    let state = std::rc::Rc::new(std::cell::RefCell::new((
        String::new(),
        std::time::Instant::now(),
    )));
    form.on_type_ahead(move |text| {
        let mut st = state.borrow_mut();
        if st.1.elapsed() > std::time::Duration::from_millis(1000) {
            st.0.clear();
        }
        // Named keys arrive as private-use/control text and never
        // feed the search; Space only extends a live buffer (paths
        // may contain it, bare Space does nothing).
        let chars: Vec<char> = text
            .chars()
            .filter(|c| {
                !c.is_control()
                    && !matches!(c, '\u{e000}'..='\u{f8ff}')
                    && (*c != ' ' || !st.0.is_empty())
            })
            .collect();
        if chars.is_empty() {
            return false;
        }
        // A run of the same char restarts so "zzz" cycles the
        // z-rows instead of extending to a needle matching none.
        if chars.len() == 1 && !st.0.is_empty() && st.0.chars().all(|c| c == chars[0]) {
            st.0.clear();
        }
        st.0.extend(chars);
        st.1 = std::time::Instant::now();
        let needle = st.0.clone();
        drop(st);
        if let Some(form) = weak.upgrade() {
            let cur = usize::try_from(form.get_current_row()).ok();
            if let Some(row) = hotkey_bind_type_ahead_target(&files, &needle, cur) {
                form.invoke_select_row(row as i32);
            }
        }
        true
    });
}

/// Pure type-ahead target over the macro-file column: the next row
/// after `cur` (wrapping) whose file starts with `needle`, or has a
/// path component starting with it (entries are full paths, so
/// typing the file name's first letters jumps to it — the Welcome
/// recent-list rule), case/Unicode-folded like the other
/// type-ahead surfaces. Extending the buffer stays on `cur` while
/// it still matches; a fresh or same-char-restarted buffer (one
/// typed unit) cycles. `cur: None` starts at the first row.
fn hotkey_bind_type_ahead_target(
    files: &[String],
    needle: &str,
    cur: Option<usize>,
) -> Option<usize> {
    let n = files.len();
    if n == 0 || needle.is_empty() {
        return None;
    }
    let needle = crate::menu_nav::fold_type_ahead_text(needle);
    let matches = |row: usize| {
        let text = crate::menu_nav::fold_type_ahead_text(&files[row]);
        text.starts_with(&needle)
            || text.contains(&format!("/{needle}"))
            || text.contains(&format!("\\{needle}"))
    };
    let cur = cur.filter(|&c| c < n);
    if crate::menu_nav::type_ahead_is_extended(&needle) {
        if let Some(cur) = cur {
            if matches(cur) {
                return Some(cur);
            }
        }
    }
    let start = cur.map(|c| c + 1).unwrap_or(0);
    (0..n)
        .map(|off| (start + off) % n)
        .find(|&row| matches(row))
}

// ===========================================================================
// UpdateProgress / UpdateFailForm — updater dialogs (no network here)
// ===========================================================================

/// `UpdateProgress` default caption text.
pub const UPDATE_PROGRESS_DEFAULT_STATUS: &str = "Downloading, please wait...";

pub fn apply_update_progress_status(form: &UpdateProgressForm, status: &str) {
    form.set_status_text(status.into());
}

/// `UpdateFailForm` radio: 0=CheckPricing (default), 1=Dismiss,
/// 2=EnterSerial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFailChoice {
    CheckPricing,
    Dismiss,
    EnterSerial,
}

impl UpdateFailChoice {
    fn to_i32(self) -> i32 {
        match self {
            Self::CheckPricing => 0,
            Self::Dismiss => 1,
            Self::EnterSerial => 2,
        }
    }

    fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Dismiss,
            2 => Self::EnterSerial,
            _ => Self::CheckPricing,
        }
    }
}

/// `rbDismiss` -> `Settings.CheckForUpdates = false`; `rbCheckPricing` ->
/// opens the purchase URL (shell's job); `rbEnterSerial` -> `Register()`
/// (the specified discards the return but `Register`'s own side effects run).
pub fn update_fail_apply_choice(choice: UpdateFailChoice, settings: &mut Settings) {
    if choice == UpdateFailChoice::Dismiss {
        settings.check_for_updates = false;
    }
}

/// `btnOK_Click` read-back.
pub fn update_fail_draft_from_form(form: &UpdateFailForm) -> (UpdateFailChoice, String, String) {
    (
        UpdateFailChoice::from_i32(form.get_choice()),
        form.get_username().to_string(),
        form.get_serial().to_string(),
    )
}

pub fn apply_update_fail_to_form(
    form: &UpdateFailForm,
    choice: UpdateFailChoice,
    username: &str,
    serial: &str,
) {
    form.set_choice(choice.to_i32());
    form.set_username(username.into());
    form.set_serial(serial.into());
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN};

    fn chord(vk: i32, mods: HotkeyModifiers) -> HotkeyChord {
        HotkeyChord { vk, mods }
    }

    // ---------------- SettingsForm ---------------------------------------

    /// Clicking a tab header must move keyboard focus to the tab
    /// strip (the desktop UI focuses the TabControl): the previously
    /// focused control sits on the page being hidden, and with no
    /// focus item the dialog scope never sees Escape/Enter/arrows
    /// again — Esc stopped cancelling and Enter stopped committing
    /// after a tab click. Arrow keys then switch tabs and Escape
    /// still cancels.
    #[test]
    fn settings_tab_header_click_keeps_dialog_keyboard() {
        // Real-component body: run it on the shared UI thread
        // (see ui_test_harness) so the Slint platform/event
        // loop is initialized once for the whole suite.
        crate::ui_test_harness::run_on_ui_thread(
            settings_tab_header_click_keeps_dialog_keyboard_body,
        );
    }

    fn settings_tab_header_click_keeps_dialog_keyboard_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = SettingsForm::new().unwrap();
        let cancel = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let cancel = cancel.clone();
            form.on_cancel(move || cancel.set(cancel.get() + 1));
        }
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let key = |form: &SettingsForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // OK -> Cancel -> tab strip -> first General checkbox: focus
        // now sits on a control of the page about to be hidden.
        for _ in 0..3 {
            key(&form, Key::Tab);
        }
        // Click the "Recording settings" header (client y 13..34
        // plus the 32px caption; the header follows "General").
        let pos = slint::LogicalPosition::new(110.0, 55.0);
        form.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        form.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        pump();
        assert_eq!(form.get_current_tab(), 1);
        // The tab strip owns focus now: Right advances the tab…
        key(&form, Key::RightArrow);
        assert_eq!(
            form.get_current_tab(),
            2,
            "arrow keys must switch tabs after a header click"
        );
        // …and Escape still reaches the dialog scope and cancels.
        key(&form, Key::Escape);
        assert_eq!(cancel.get(), 1, "Escape must cancel after a tab click");
        form.hide().unwrap();
    }

    /// Tab-strip arrows are exact bare chords, like the radio-group
    /// arrows: Ctrl/Alt/Shift+arrow (and Win+arrow, a window-
    /// management chord) are not tab keys and must fall through.
    /// The tab scope matched arrows with any modifiers, so e.g.
    /// Win+Right switched tabs instead of snapping the window and
    /// Ctrl+Right was swallowed as a tab switch.
    #[test]
    fn settings_tab_modified_arrows_do_not_switch_tabs() {
        crate::ui_test_harness::run_on_ui_thread(
            settings_tab_modified_arrows_do_not_switch_tabs_body,
        );
    }

    fn settings_tab_modified_arrows_do_not_switch_tabs_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = SettingsForm::new().unwrap();
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        // Click the "Recording settings" header so the tab strip
        // owns focus (same setup as the header-click test above).
        let pos = slint::LogicalPosition::new(110.0, 55.0);
        form.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        form.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        pump();
        assert_eq!(form.get_current_tab(), 1);
        let press = |form: &SettingsForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            pump();
        };
        let release = |form: &SettingsForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        let key = |form: &SettingsForm, k: Key| {
            press(form, k);
            release(form, k);
        };
        for modifier in [Key::Control, Key::Alt, Key::Shift] {
            press(&form, modifier);
            key(&form, Key::RightArrow);
            release(&form, modifier);
            assert_eq!(
                form.get_current_tab(),
                1,
                "modified Right must not switch tabs"
            );
            press(&form, modifier);
            key(&form, Key::LeftArrow);
            release(&form, modifier);
            assert_eq!(
                form.get_current_tab(),
                1,
                "modified Left must not switch tabs"
            );
        }
        // Bare arrows still switch, both ways.
        key(&form, Key::RightArrow);
        assert_eq!(form.get_current_tab(), 2, "bare Right must switch tabs");
        key(&form, Key::LeftArrow);
        assert_eq!(form.get_current_tab(), 1, "bare Left must switch tabs");
        form.hide().unwrap();
    }

    /// Disabling or hiding the playback-speed TrackBar
    /// mid-drag must end the drag latch. Disable/re-enable
    /// already ended it (focus/cancel side effects), but
    /// hiding the dialog (or its tab page) mid-drag did
    /// not: the button-up lands outside the hidden window
    /// and is never delivered, so plain pointer movement
    /// after re-show kept moving the value with no button
    /// held. (The spinner sibling already ends its
    /// hold-repeat on disable; see
    /// `spinner_hold_repeat_stops_on_disable`.)
    #[test]
    fn trackbar_drag_stops_on_disable_and_hide() {
        crate::ui_test_harness::run_on_ui_thread(trackbar_drag_stops_on_disable_and_hide_body);
    }

    fn trackbar_drag_stops_on_disable_and_hide_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        // TrackBar client (163,56) 156x45 plus the 32px
        // caption: window x 163..319, y 88..133.
        let press = |form: &SettingsForm, x: f32| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(x, 110.0),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let release = |form: &SettingsForm, x: f32| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(x, 110.0),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let moved = |form: &SettingsForm, x: f32| {
            form.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, 110.0),
            });
            pump();
        };
        let form = SettingsForm::new().unwrap();
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.set_current_tab(2);
        form.set_playback_ignore_timeouts(false);
        form.show().unwrap();
        pump();

        // Disable mid-drag and re-enable before any release:
        // the drag must not resume on movement (a grabbed
        // release-while-disabled happens to clear the latch,
        // so probe the no-release path), nor after the
        // eventual release with no button held.
        press(&form, 241.0);
        let held = form.get_speed_position();
        form.set_playback_ignore_timeouts(true);
        pump();
        moved(&form, 310.0);
        form.set_playback_ignore_timeouts(false);
        pump();
        moved(&form, 170.0);
        assert_eq!(
            form.get_speed_position(),
            held,
            "trackbar drag must not resume after disable/re-enable"
        );
        release(&form, 170.0);

        // Hide the whole dialog mid-drag (Esc/OK with the
        // other hand): the button-up lands outside the
        // hidden window and is never delivered, so re-showing
        // must not resume the drag on plain movement.
        press(&form, 241.0);
        let held = form.get_speed_position();
        form.hide().unwrap();
        // Hiding a focused window deactivates it (the OS
        // event the harness must dispatch explicitly, as in
        // the spinner deactivation test).
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        pump();
        form.show().unwrap();
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        pump();
        moved(&form, 170.0);
        assert_eq!(
            form.get_speed_position(),
            held,
            "trackbar drag must not resume after dialog hide/show"
        );
        release(&form, 170.0);

        // Hide the tab page mid-drag and re-show before any
        // release: movement must not drag either.
        press(&form, 241.0);
        let held = form.get_speed_position();
        form.set_current_tab(0);
        pump();
        form.set_current_tab(2);
        pump();
        moved(&form, 170.0);
        assert_eq!(
            form.get_speed_position(),
            held,
            "trackbar drag must not resume after tab hide/re-show"
        );
        release(&form, 170.0);

        // A fresh drag still moves the value, and releasing
        // ends it.
        press(&form, 170.0);
        let low = form.get_speed_position();
        moved(&form, 310.0);
        let high = form.get_speed_position();
        assert!(high > low, "fresh drag must move value {low} -> {high}");
        release(&form, 310.0);
        moved(&form, 170.0);
        assert_eq!(form.get_speed_position(), high);
        form.hide().unwrap();
    }

    /// Bare-key dialog actions are exact bare chords, like the
    /// settings-tab and radio-group arrows: a modified chord is
    /// not the bare key and must fall through. The spin field
    /// stepped on Ctrl/Alt/Shift+Up/Down (Shift+arrow is text
    /// selection in the edit part, Win/Cmd+arrow is window/text
    /// navigation), the track bar moved on modified
    /// arrows/Page/Home/End, and F2/F3 fired on modified chords
    /// (Ctrl/Alt/Shift+F2 overwrote the captured position/colour
    /// or confirmed the colour picker, Ctrl+F3 hid the recorder).
    #[test]
    fn modified_bare_key_chords_do_not_trigger_dialog_actions() {
        crate::ui_test_harness::run_on_ui_thread(
            modified_bare_key_chords_do_not_trigger_dialog_actions_body,
        );
    }

    fn modified_bare_key_chords_do_not_trigger_dialog_actions_body() {
        use std::cell::Cell;
        use std::rc::Rc;

        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;

        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        fn press<W: slint::ComponentHandle>(form: &W, k: Key) {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            pump();
        }
        fn release<W: slint::ComponentHandle>(form: &W, k: Key) {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        }
        fn key<W: slint::ComponentHandle>(form: &W, k: Key) {
            press(form, k);
            release(form, k);
        }
        fn chord<W: slint::ComponentHandle>(form: &W, modifier: Key, k: Key) {
            press(form, modifier);
            key(form, k);
            release(form, modifier);
        }
        fn click<W: slint::ComponentHandle>(form: &W, x: f32, y: f32) {
            let pos = slint::LogicalPosition::new(x, y);
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Left,
            });
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Left,
            });
            pump();
        }

        // WinSpinInt (interface scale) + WinTrackBar (playback
        // speed) on the Settings form.
        let form = SettingsForm::new().unwrap();
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.show().unwrap();
        pump();
        click(&form, 210.0, 343.0);
        form.set_ui_scale_percent(100);
        pump();
        for modifier in [Key::Control, Key::Alt, Key::Shift] {
            chord(&form, modifier, Key::UpArrow);
            assert_eq!(
                form.get_ui_scale_percent(),
                100,
                "modified Up must not step the spin field"
            );
            chord(&form, modifier, Key::DownArrow);
            assert_eq!(
                form.get_ui_scale_percent(),
                100,
                "modified Down must not step the spin field"
            );
        }
        key(&form, Key::UpArrow);
        assert_eq!(form.get_ui_scale_percent(), 101, "bare Up must step");
        key(&form, Key::DownArrow);
        assert_eq!(form.get_ui_scale_percent(), 100, "bare Down must step");

        form.set_current_tab(2);
        pump();
        click(&form, 241.0, 110.0);
        form.set_speed_position(5.0);
        pump();
        for modifier in [Key::Control, Key::Alt, Key::Shift] {
            for k in [
                Key::RightArrow,
                Key::LeftArrow,
                Key::UpArrow,
                Key::DownArrow,
                Key::PageUp,
                Key::PageDown,
                Key::Home,
                Key::End,
            ] {
                chord(&form, modifier, k);
                assert_eq!(
                    form.get_speed_position(),
                    5.0,
                    "modified {k:?} must not move the track bar"
                );
            }
        }
        key(&form, Key::RightArrow);
        assert_eq!(form.get_speed_position(), 6.0, "bare Right must move");
        key(&form, Key::Home);
        assert_eq!(form.get_speed_position(), 1.0, "bare Home must jump");
        key(&form, Key::End);
        assert_eq!(form.get_speed_position(), 10.0, "bare End must jump");
        form.hide().unwrap();

        // EditMouseForm F2 (capture position) / F3 (hide recorder).
        let mouse = crate::EditMouseForm::new().unwrap();
        mouse.set_poll_active(false);
        let captures = Rc::new(Cell::new(0));
        let hides = Rc::new(Cell::new(0));
        {
            let captures = Rc::clone(&captures);
            mouse.on_capture_position(move || captures.set(captures.get() + 1));
            let hides = Rc::clone(&hides);
            mouse.on_hide_recorder(move || hides.set(hides.get() + 1));
        }
        mouse.show().unwrap();
        pump();
        mouse.invoke_focus_primary();
        pump();
        for modifier in [Key::Control, Key::Alt, Key::Shift] {
            chord(&mouse, modifier, Key::F2);
            chord(&mouse, modifier, Key::F3);
        }
        assert_eq!(captures.get(), 0, "modified F2 must not capture");
        assert_eq!(hides.get(), 0, "modified F3 must not hide");
        key(&mouse, Key::F2);
        assert_eq!(captures.get(), 1, "bare F2 must capture");
        key(&mouse, Key::F3);
        assert_eq!(hides.get(), 1, "bare F3 must hide");
        mouse.hide().unwrap();

        // EditFindPixelForm F2 (sample colour).
        let find = crate::EditFindPixelForm::new().unwrap();
        let picks = Rc::new(Cell::new(0));
        {
            let picks = Rc::clone(&picks);
            find.on_f2_pick(move || picks.set(picks.get() + 1));
        }
        find.show().unwrap();
        pump();
        find.invoke_focus_primary();
        pump();
        for modifier in [Key::Control, Key::Alt, Key::Shift] {
            chord(&find, modifier, Key::F2);
        }
        assert_eq!(picks.get(), 0, "modified F2 must not pick");
        key(&find, Key::F2);
        assert_eq!(picks.get(), 1, "bare F2 must pick");
        find.hide().unwrap();

        // ColorPickerForm F2 (confirm pick and close).
        let picker = crate::ColorPickerForm::new().unwrap();
        picker.set_poll_active(false);
        let confirms = Rc::new(Cell::new(0));
        {
            let confirms = Rc::clone(&confirms);
            picker.on_confirm(move || confirms.set(confirms.get() + 1));
        }
        picker.show().unwrap();
        pump();
        for modifier in [Key::Control, Key::Alt, Key::Shift] {
            chord(&picker, modifier, Key::F2);
        }
        assert_eq!(confirms.get(), 0, "modified F2 must not confirm");
        key(&picker, Key::F2);
        assert_eq!(confirms.get(), 1, "bare F2 must confirm");
        picker.hide().unwrap();
    }

    /// The F2 pick/confirm latch (`f2-down`) is armed by a bare
    /// F2 press and fired by the release. If the release lands
    /// elsewhere — Alt+Tab mid-hold, Esc closing the dialog, a
    /// modal picker opening under the held key — the latch
    /// stayed armed, and a later *modified* F2 chord (whose
    /// press deliberately does not latch) fired the pick on
    /// its release, overwriting the colour / confirming the
    /// picker with no bare F2 tap. The release must be bare
    /// too, like EditMouseForm's F2/F3 release check.
    #[test]
    fn f2_latch_does_not_survive_missed_release() {
        crate::ui_test_harness::run_on_ui_thread(
            f2_latch_does_not_survive_missed_release_body,
        );
    }

    fn f2_latch_does_not_survive_missed_release_body() {
        use std::cell::Cell;
        use std::rc::Rc;

        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;

        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        fn press<W: slint::ComponentHandle>(form: &W, k: Key) {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            pump();
        }
        fn release<W: slint::ComponentHandle>(form: &W, k: Key) {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        }
        // Arm the latch with a bare F2 press, deactivate (the
        // release lands in the other app and is never
        // delivered), reactivate, then tap a modified F2: it
        // must not fire. A fresh bare tap still must.
        macro_rules! check {
            ($form:expr, $count:expr, $what:expr) => {{
                press(&$form, Key::F2);
                $form
                    .window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(false));
                pump();
                $form
                    .window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(true));
                pump();
                press(&$form, Key::Control);
                press(&$form, Key::F2);
                release(&$form, Key::F2);
                release(&$form, Key::Control);
                assert_eq!(
                    $count.get(),
                    0,
                    concat!($what, ": modified F2 after missed release must not fire")
                );
                press(&$form, Key::F2);
                release(&$form, Key::F2);
                assert_eq!(
                    $count.get(),
                    1,
                    concat!($what, ": fresh bare F2 must still fire")
                );
                $form.hide().unwrap();
            }};
        }

        let find = crate::EditFindPixelForm::new().unwrap();
        let picks = Rc::new(Cell::new(0));
        {
            let picks = Rc::clone(&picks);
            find.on_f2_pick(move || picks.set(picks.get() + 1));
        }
        find.show().unwrap();
        pump();
        find.invoke_focus_primary();
        pump();
        check!(find, picks, "EditFindPixelForm");

        let if_pixel = crate::EditIfPixelForm::new().unwrap();
        let picks = Rc::new(Cell::new(0));
        {
            let picks = Rc::clone(&picks);
            if_pixel.on_f2_pick(move || picks.set(picks.get() + 1));
        }
        if_pixel.show().unwrap();
        pump();
        if_pixel.invoke_focus_primary();
        pump();
        check!(if_pixel, picks, "EditIfPixelForm");

        let if_found = crate::EditIfPixelFoundForm::new().unwrap();
        let picks = Rc::new(Cell::new(0));
        {
            let picks = Rc::clone(&picks);
            if_found.on_f2_pick(move || picks.set(picks.get() + 1));
        }
        if_found.show().unwrap();
        pump();
        if_found.invoke_focus_primary();
        pump();
        check!(if_found, picks, "EditIfPixelFoundForm");

        let picker = crate::ColorPickerForm::new().unwrap();
        picker.set_poll_active(false);
        let confirms = Rc::new(Cell::new(0));
        {
            let confirms = Rc::clone(&confirms);
            picker.on_confirm(move || confirms.set(confirms.get() + 1));
        }
        picker.show().unwrap();
        pump();
        check!(picker, confirms, "ColorPickerForm");
    }

    #[test]
    fn settings_round_trip_preserves_all_fields() {
        let s = Settings {
            playback_speed: 3,
            number_of_playbacks: 7,
            spy_mode: true,
            record_mouse_offsets: true,
            step_by_step_play_key: 0x71,
            hide_recording_confirmation: true,
            ui_scale_percent: 150,
            ..Default::default()
        };
        let draft = SettingsDraft::from_settings(&s);
        let mut back = Settings::default();
        draft.apply_to_settings(&mut back);
        // serde equality on the persisted shape (window geometry is
        // serialized but untouched by the dialog).
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            serde_json::to_string(&back).unwrap()
        );
    }

    /// An untouched Settings OK through the real form (seed, show,
    /// pump the `changed` handlers, read back, commit) must keep
    /// every stored value the dialog can represent, including the
    /// unusual combinations no single control shows faithfully:
    /// auto-close checked while auto-play is off (the coupling
    /// handler clears it on a user toggle, never on seed),
    /// pause-on-mouse checked while input blocking disables its
    /// box, mouse-recording options set while mouse recording is
    /// off, relative-coords and offsets both on, ignore-timeouts
    /// with the speed slider disabled at its slowest end
    /// (speed 0), infinite playbacks (0), the scale spin at both
    /// bounds, an unbound chord still carrying modifiers, alias
    /// and boundary VK spellings, and the fields the dialog does
    /// not edit at all (toolbars, update check, maximized flag,
    /// window geometry) riding through the commit candidate.
    #[test]
    fn settings_form_untouched_ok_preserves_unusual_values() {
        crate::ui_test_harness::run_on_ui_thread(
            settings_form_untouched_ok_preserves_unusual_values_body,
        );
    }

    fn settings_form_untouched_ok_preserves_unusual_values_body() {
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let cases = [
            Settings {
                auto_play_shell_open: false,
                auto_close_shell_open: true,
                disable_startup_screen: true,
                play_rec_forms_on_the_right: true,
                hide_recording_confirmation: true,
                ui_scale_percent: 50,
                enable_mouse_recording: false,
                enable_keyboard_recording: false,
                spy_mode: true,
                record_mouse_moves: false,
                record_relative_mouse_coords: true,
                record_mouse_offsets: true,
                invert_mouse_buttons: true,
                hide_play_wnd: true,
                block_input_on_playback: true,
                pause_on_mouse: true,
                dont_restore_mouse_position_after_playback: true,
                playback_ignore_timeouts: true,
                playback_speed: 0,
                number_of_playbacks: 0,
                pause_play_key: 0,
                pause_play_key_mod: HotkeyModifiers::CONTROL,
                abort_play_key: 160,
                abort_play_key_mod: HotkeyModifiers::SHIFT | HotkeyModifiers::WIN,
                record_key: 19,
                record_key_mod: HotkeyModifiers::ALT,
                abort_rec_key: 255,
                abort_rec_key_mod: HotkeyModifiers(15),
                step_by_step_play_key: 1,
                step_by_step_play_key_mod: HotkeyModifiers::NONE,
                standart_toolbar: false,
                insert_toolbar: false,
                check_for_updates: false,
                start_maximized: true,
                window_top: 12345,
                window_left: 23456,
                window_width: 32767,
                window_height: 1,
                ..Default::default()
            },
            Settings {
                auto_play_shell_open: true,
                auto_close_shell_open: false,
                ui_scale_percent: 300,
                playback_speed: 9,
                number_of_playbacks: 99999,
                window_top: 0,
                window_left: 0,
                window_width: 1,
                window_height: 32767,
                ..Default::default()
            },
        ];
        for s in cases {
            let form = SettingsForm::new().unwrap();
            load_settings_form(&form, &s);
            form.show().unwrap();
            pump();
            let mut back = s.clone();
            settings_draft_from_form(&form).commit(&mut back).unwrap();
            form.hide().unwrap();
            assert_eq!(
                serde_json::to_string(&s).unwrap(),
                serde_json::to_string(&back).unwrap()
            );
        }
    }

    #[test]
    fn ui_scale_percent_commits_clamped_and_rejects_garbage() {
        // Typed values clamp to 50..=300 on OK; garbage text rejects
        // like the playbacks spin (U2) instead of keeping a stale %.
        let mut draft = SettingsDraft::from_settings(&Settings::default());
        assert_eq!(draft.ui_scale_percent, 100);
        draft.ui_scale_percent_text = "150".into();
        let mut settings = Settings::default();
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.ui_scale_percent, 150);
        draft.ui_scale_percent_text = "999".into();
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.ui_scale_percent, UI_SCALE_PERCENT_MAX);
        draft.ui_scale_percent_text = "10".into();
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.ui_scale_percent, UI_SCALE_PERCENT_MIN);
        draft.ui_scale_percent_text = "abc".into();
        let before = settings.ui_scale_percent;
        assert!(draft.commit(&mut settings).is_err());
        assert_eq!(settings.ui_scale_percent, before);
        // A hand-edited out-of-range store loads clamped into the spin.
        let stored = Settings {
            ui_scale_percent: 500,
            ..Default::default()
        };
        let draft = SettingsDraft::from_settings(&stored);
        assert_eq!(draft.ui_scale_percent, UI_SCALE_PERCENT_MAX);
        assert_eq!(draft.ui_scale_percent_text, "300");
    }

    #[test]
    fn settings_playbacks_negative_text_never_becomes_infinite() {
        // 0 is the deliberate "infinite playback" sentinel, so a
        // typed negative (or a fraction that truncates to 0) must
        // not clamp into it on OK — the dialog stays open with the
        // live settings untouched, like garbage text. An explicit
        // 0 still commits as infinite, and over-max still clamps.
        let mut settings = Settings::default();
        for bad in ["-5", "-1", "0.5"] {
            let mut draft = SettingsDraft::from_settings(&settings);
            draft.number_of_playbacks_text = bad.into();
            assert_eq!(
                draft.commit(&mut settings).unwrap_err().message,
                "Invalid number in \"Number of playbacks\".",
                "{bad:?} must reject instead of becoming infinite (0)"
            );
            assert_eq!(settings.number_of_playbacks, 1);
        }
        let mut draft = SettingsDraft::from_settings(&settings);
        draft.number_of_playbacks_text = "0".into();
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.number_of_playbacks, 0);
        draft.number_of_playbacks_text = "999999".into();
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.number_of_playbacks, MAX_NUMBER_OF_PLAYBACKS);
        // A stored negative (hand-edited / in-memory garbage) seeds
        // as the single-pass default the load sanitize uses, so an
        // untouched OK neither wedges nor turns it infinite; the
        // reopened dialog shows the saved value.
        let stored = Settings {
            number_of_playbacks: -5,
            ..Default::default()
        };
        let draft = SettingsDraft::from_settings(&stored);
        assert_eq!(draft.number_of_playbacks, 1);
        assert_eq!(draft.number_of_playbacks_text, "1");
        let mut back = stored.clone();
        draft.commit(&mut back).unwrap();
        assert_eq!(back.number_of_playbacks, 1);
        assert_eq!(
            SettingsDraft::from_settings(&back).number_of_playbacks_text,
            "1"
        );
    }

    /// A validation error must take the user to the bad field: OK
    /// validates every tab at once (playbacks on Playback, scale on
    /// General, hotkey pairs on Keyboard shortcuts), so an error
    /// raised while another tab is showing used to leave the user
    /// hunting through tabs for a field the message only named.
    /// `reveal_settings_error` switches to the field's tab and
    /// focuses it (spin text selected, kept verbatim for editing).
    #[test]
    fn settings_validation_error_reveals_bad_field_tab_and_focus() {
        // Real-component body: run it on the shared UI thread
        // (see ui_test_harness) so the Slint platform/event
        // loop is initialized once for the whole suite.
        crate::ui_test_harness::run_on_ui_thread(
            settings_validation_error_reveals_bad_field_tab_and_focus_body,
        );
    }

    fn settings_validation_error_reveals_bad_field_tab_and_focus_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = SettingsForm::new().unwrap();
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.show().unwrap();
        pump();
        let type_key = |form: &SettingsForm, text: &str| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
            pump();
        };

        // Bad playbacks count (Playback tab) while General shows.
        form.set_current_tab(0);
        form.set_number_of_playbacks_text("-5".into());
        pump();
        let err = settings_draft_from_form(&form)
            .commit(&mut Settings::default())
            .unwrap_err();
        assert_eq!(err.field, SettingsErrorField::NumberOfPlaybacks);
        reveal_settings_error(&form, &err);
        pump();
        assert_eq!(form.get_current_tab(), 2, "must switch to Playback tab");
        assert_eq!(
            form.get_number_of_playbacks_text().as_str(),
            "-5",
            "bad text stays verbatim for editing"
        );
        // Focus + selection proof: typing replaces the whole text.
        type_key(&form, "7");
        assert_eq!(form.get_number_of_playbacks_text().as_str(), "7");

        // Bad interface scale (General tab) while Playback shows.
        form.set_ui_scale_percent_text("abc".into());
        pump();
        let err = settings_draft_from_form(&form)
            .commit(&mut Settings::default())
            .unwrap_err();
        assert_eq!(err.field, SettingsErrorField::InterfaceScale);
        reveal_settings_error(&form, &err);
        pump();
        assert_eq!(form.get_current_tab(), 0, "must switch to General tab");
        assert_eq!(form.get_ui_scale_percent_text().as_str(), "abc");
        type_key(&form, "9");
        assert_eq!(form.get_ui_scale_percent_text().as_str(), "9");

        // Duplicate hotkey (Keyboard shortcuts tab) while General
        // shows: Record set to the Play/Pause chord.
        form.set_ui_scale_percent_text("100".into());
        form.set_hk_record_vk(form.get_hk_pause_play_vk());
        form.set_hk_record_mods(form.get_hk_pause_play_mods());
        pump();
        let err = settings_draft_from_form(&form)
            .commit(&mut Settings::default())
            .unwrap_err();
        assert_eq!(err.field, SettingsErrorField::RecordHotkey);
        reveal_settings_error(&form, &err);
        pump();
        assert_eq!(form.get_current_tab(), 3, "must switch to hotkeys tab");
        // Focus proof: a bare F9 lands in the Record control.
        form.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::F9.into(),
        });
        form.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::F9.into(),
        });
        pump();
        assert_eq!(
            form.get_hk_record_vk(),
            0x78,
            "Record control must hold focus"
        );
        form.hide().unwrap();
    }

    /// WinSpinInt buffer discipline (same class as the Schedule
    /// first-run fix): typed text must stay in the buffer exactly
    /// as typed until OK validates it. The widget used to sync
    /// every float-looking prefix into `value`, whose clamp then
    /// rewrote the buffer — with Minimum=50 the first keystroke
    /// of "150" became "50" (and the next digit "505" -> "300"),
    /// so no in-range scale could be typed at all, and "1e3"
    /// silently became "1000" instead of failing OK validation
    /// like the decimal parser requires. Spinner/programmatic
    /// `value` writes still rewrite the buffer canonically.
    #[test]
    fn spin_typed_text_stays_in_buffer_until_ok_validation() {
        // Real-component body: run it on the shared UI thread
        // (see ui_test_harness) so the Slint platform/event
        // loop is initialized once for the whole suite.
        crate::ui_test_harness::run_on_ui_thread(
            spin_typed_text_stays_in_buffer_until_ok_validation_body,
        );
    }

    fn spin_typed_text_stays_in_buffer_until_ok_validation_body() {
        use slint::ComponentHandle as _;
        // Slint `changed` handlers run on frame evaluation, so the
        // form must be shown and pumped between keystrokes like a
        // real GUI session (Xvfb in CI) — reading back immediately
        // after a set would miss the rewrite entirely.
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = SettingsForm::new().unwrap();
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.show().unwrap();
        pump();
        // Typing "150" keystroke by keystroke (select-all first).
        for typed in ["1", "15", "150"] {
            form.set_ui_scale_percent_text(typed.into());
            pump();
            assert_eq!(
                form.get_ui_scale_percent_text().as_str(),
                typed,
                "typed prefix {typed:?} must not be clamped/rewritten"
            );
        }
        let draft = settings_draft_from_form(&form);
        let mut settings = Settings::default();
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.ui_scale_percent, 150);
        // Exponent text is not a decimal the OK parser accepts:
        // it must survive in the buffer and reject, not convert.
        form.set_number_of_playbacks_text("1e3".into());
        pump();
        assert_eq!(form.get_number_of_playbacks_text().as_str(), "1e3");
        let draft = settings_draft_from_form(&form);
        assert!(draft.commit(&mut Settings::default()).is_err());
        // Internal whitespace is not a number the OK parser
        // accepts either: the buffer stays verbatim, the
        // widget value must not sync to the joined halves
        // (150), and OK rejects instead of applying it.
        form.set_number_of_playbacks_text("1".into());
        form.set_ui_scale_percent(100);
        pump();
        form.set_ui_scale_percent_text("1 50".into());
        pump();
        assert_eq!(form.get_ui_scale_percent_text().as_str(), "1 50");
        assert_eq!(
            form.get_ui_scale_percent(),
            100,
            "internal-whitespace text must not sync the widget value"
        );
        let draft = settings_draft_from_form(&form);
        assert!(draft.commit(&mut Settings::default()).is_err());
        // A programmatic/spinner value write still mirrors into
        // the buffer (clamped), so stepping shows the new number.
        form.set_ui_scale_percent(125);
        pump();
        assert_eq!(form.get_ui_scale_percent_text().as_str(), "125");
        form.set_ui_scale_percent(999);
        pump();
        assert_eq!(form.get_ui_scale_percent_text().as_str(), "300");
        form.hide().unwrap();
    }

    /// Stepping a spin field whose typed buffer is out of range
    /// must step from the number the user sees (clamped into
    /// range first), not rewrite the buffer from the stale
    /// in-range `value`: with the interface scale at 100
    /// (range 50..300), typing 999999 and pressing the down
    /// spinner used to show 99, and typing -5 and pressing up
    /// showed 101. Clamp-then-step also means the pressed
    /// direction always moves (or pins at the bound with the
    /// buffer canonicalised). Text that is not a finite number
    /// keeps the previous behaviour: step from the last valid
    /// value and rewrite the buffer.
    #[test]
    fn spin_step_clamps_typed_text_before_stepping() {
        crate::ui_test_harness::run_on_ui_thread(spin_step_clamps_typed_text_before_stepping_body);
    }

    fn spin_step_clamps_typed_text_before_stepping_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = SettingsForm::new().unwrap();
        apply_settings_draft_to_form(&SettingsDraft::from_settings(&Settings::default()), &form);
        form.show().unwrap();
        pump();
        // Interface-scale spin field: page (16,34) + field
        // (180,267,60x20) + 32px caption; spinner halves are
        // the rightmost 18px, split at the vertical middle.
        let click = |x: f32, y: f32| {
            let pos = slint::LogicalPosition::new(x, y);
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Left,
            });
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Left,
            });
            pump();
        };
        // Reset the stale value, type `typed` verbatim, press a
        // spinner half, and check the rewritten buffer/value.
        let step_click = |old: i32, typed: &str, up: bool, want: &str| {
            form.set_ui_scale_percent(old);
            pump();
            form.set_ui_scale_percent_text(typed.into());
            pump();
            assert_eq!(
                form.get_ui_scale_percent_text().as_str(),
                typed,
                "typed buffer must stay verbatim until the step"
            );
            click(246.0, if up { 338.0 } else { 348.0 });
            assert_eq!(
                form.get_ui_scale_percent_text().as_str(),
                want,
                "old={old} typed={typed:?} up={up}"
            );
            assert_eq!(form.get_ui_scale_percent(), want.parse::<i32>().unwrap());
        };
        // Out of range above: clamp to 300, then step.
        step_click(100, "999999", false, "299");
        step_click(100, "999999", true, "300");
        // Already at the bound: still canonicalise the buffer.
        step_click(300, "999999", true, "300");
        // Out of range below (negative text, minimum 50).
        step_click(100, "-5", true, "51");
        step_click(100, "-5", false, "50");
        step_click(50, "-5", false, "50");
        // Decimal text truncates toward zero like the OK
        // parser, after clamping into range.
        step_click(100, "300.9", false, "299");
        step_click(100, "49.9", true, "51");
        step_click(100, "150.9", true, "151");
        step_click(100, "150.9", false, "149");
        // Spellings the OK parser accepts (group separators,
        // trailing sign, surrounding whitespace) step from the
        // typed number too, not the stale value: "1,000" clamps
        // to 300 before stepping, "250-" is -250.
        step_click(100, "1,000", false, "299");
        step_click(100, "1,50", true, "151");
        step_click(100, "250-", true, "51");
        step_click(100, " 150 ", true, "151");
        // Exponent text the OK parser rejects must not be
        // converted into an accepted value by stepping either.
        step_click(100, "2e2", true, "101");
        step_click(100, ",150", true, "101");
        // Internal whitespace is likewise rejected by the OK
        // parser (only surrounding whitespace trims), so
        // stepping must not silently join the halves into a
        // number the user never entered ("1 50" -> 151), and a
        // group separator after the decimal point ("150.5,0")
        // must not be dropped into an accepted 150.5 either.
        // Both step from the last valid value like other
        // garbage text.
        step_click(100, "1 50", true, "101");
        step_click(100, "1  50", true, "101");
        step_click(100, "1\t50", true, "101");
        step_click(100, "- 5", true, "101");
        step_click(100, "250 -", true, "101");
        step_click(100, "150.5,0", true, "101");
        // Surrounding tab whitespace and a group separator
        // before the decimal point stay accepted spellings.
        step_click(100, "\t150\t", true, "151");
        step_click(100, "1,50.5", true, "151");
        // Not a finite number: step from the last valid value.
        step_click(100, "abc", true, "101");
        step_click(100, "", false, "99");
        step_click(100, "NaN", true, "101");
        step_click(100, "inf", true, "101");
        step_click(100, "-inf", false, "99");
        // Arrow keys share the same stepping path.
        click(210.0, 343.0);
        for (typed, key, want) in [
            ("999999", Key::UpArrow, "300"),
            ("999999", Key::DownArrow, "299"),
            ("-5", Key::UpArrow, "51"),
            ("-5", Key::DownArrow, "50"),
        ] {
            form.set_ui_scale_percent(100);
            pump();
            form.set_ui_scale_percent_text(typed.into());
            pump();
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            pump();
            assert_eq!(
                form.get_ui_scale_percent_text().as_str(),
                want,
                "arrow typed={typed:?} key={key:?}"
            );
        }
        form.hide().unwrap();
    }

    #[test]
    fn speed_position_mapping_matches_csharp() {
        // trackBar = 10 - PlaybackSpeed.
        assert_eq!(speed_position_from_playback_speed(5), 5);
        assert_eq!(speed_position_from_playback_speed(1), 9);
        assert_eq!(speed_position_from_playback_speed(9), 1);
        // btnOK_Click: Value==0 -> 9, else 10 - Value.
        assert_eq!(playback_speed_from_position(0), 9);
        assert_eq!(playback_speed_from_position(5), 5);
        assert_eq!(playback_speed_from_position(9), 1);
        // Out-of-range speeds clamp into the trackbar range (higher
        // speed -> lower slider position).
        assert_eq!(speed_position_from_playback_speed(0), SPEED_POSITION_MAX);
        assert_eq!(speed_position_from_playback_speed(12), SPEED_POSITION_MIN);
        // Extreme crafted values land on the nearest end instead
        // of overflowing `10 - speed` (panic in debug, wrap to
        // the wrong end in release).
        assert_eq!(
            speed_position_from_playback_speed(i32::MIN),
            SPEED_POSITION_MAX
        );
        assert_eq!(
            speed_position_from_playback_speed(i32::MAX),
            SPEED_POSITION_MIN
        );
        assert_eq!(playback_speed_from_position(i32::MIN), 9);
        assert_eq!(playback_speed_from_position(i32::MAX), 0);
        assert_eq!(playback_speed_from_position(-5), 9);
        assert_eq!(playback_speed_from_position(11), 0);
    }

    #[test]
    fn settings_draft_prefill_normalizes_crafted_hotkey_chords() {
        // A chord outside the representable range (VK past the
        // byte range, stray modifier bits) prefills as the chord
        // that can actually arm — unbound / masked — like the
        // settings load sanitize, instead of riding through an
        // untouched OK back into the live settings. In-range
        // values (alias VK spellings included) pass verbatim.
        let mut s = Settings::default();
        s.record_key = 999;
        s.record_key_mod = HotkeyModifiers(0x4002);
        s.pause_play_key = -5;
        s.abort_play_key = 0x2A; // Print alias spelling, kept
        let d = SettingsDraft::from_settings(&s);
        assert_eq!(d.record.vk, 0);
        assert_eq!(d.record.mods, HotkeyModifiers::CONTROL);
        assert_eq!(d.pause_play.vk, 0);
        assert_eq!(d.abort_play.vk, 0x2A);
        let mut back = s.clone();
        d.commit(&mut back).unwrap();
        assert_eq!(back.record_key, 0);
        assert_eq!(back.pause_play_key, 0);
        assert_eq!(back.abort_play_key, 0x2A);
    }

    #[test]
    fn settings_draft_win_key_vks_seed_and_commit_unbound() {
        // A stored LWin/RWin VK (91/92, hand-edited or imported)
        // renders as "None" in every Settings capture control and
        // capture can never produce it (a bare Win press is the
        // Win modifier), yet an untouched OK wrote it back and
        // the runtime armed the Win key itself. It must seed and
        // commit as unbound for all five actions — modifiers
        // surviving per-field — so display, commit and
        // registration agree; two healed chords are not a
        // duplicate-hotkey conflict either.
        let mut s = Settings::default();
        s.pause_play_key = 91;
        s.abort_play_key = 92;
        s.record_key = 91;
        s.abort_rec_key = 92;
        s.step_by_step_play_key = 91;
        s.record_key_mod = HotkeyModifiers::CONTROL;
        let d = SettingsDraft::from_settings(&s);
        assert_eq!(d.pause_play.vk, 0);
        assert_eq!(d.abort_play.vk, 0);
        assert_eq!(d.record.vk, 0);
        assert_eq!(d.abort_rec.vk, 0);
        assert_eq!(d.step_by_step.vk, 0);
        assert_eq!(d.record.mods, HotkeyModifiers::CONTROL);
        let mut back = s.clone();
        d.commit(&mut back).unwrap();
        assert_eq!(back.pause_play_key, 0);
        assert_eq!(back.abort_play_key, 0);
        assert_eq!(back.record_key, 0);
        assert_eq!(back.abort_rec_key, 0);
        assert_eq!(back.step_by_step_play_key, 0);
        assert_eq!(back.record_key_mod, HotkeyModifiers::CONTROL);

        // A draft chord minted outside the prefill/form paths
        // heals on commit too, and identical 91/92 chords do not
        // wedge OK as a duplicate.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.record.vk = 91;
        d.pause_play.vk = 91;
        d.pause_play.mods = d.record.mods;
        assert!(d.validate_hotkeys().is_ok());
        let mut back = Settings::default();
        d.commit(&mut back).unwrap();
        assert_eq!(back.record_key, 0);
        assert_eq!(back.pause_play_key, 0);
    }

    #[test]
    fn settings_draft_preserves_playback_speed_zero() {
        // PlaybackSpeed 0 is in range (the load clamp's deliberate
        // floor, coefficient 1.3^-5), but the trackbar used to stop
        // at position 9 (= speed 1): merely opening Settings and
        // clicking OK silently rewrote a stored 0 to 1. The slider
        // must represent 0 (position 10) so an untouched OK
        // round-trips it.
        let mut settings = Settings {
            playback_speed: 0,
            ..Settings::default()
        };
        let draft = SettingsDraft::from_settings(&settings);
        assert_eq!(draft.speed_position, 10);
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.playback_speed, 0);
        assert_eq!(playback_speed_from_position(10), 0);
    }

    #[test]
    fn validate_hotkeys_reports_first_conflict_in_csharp_order() {
        let mut d = SettingsDraft::from_settings(&Settings::default());
        assert!(d.validate_hotkeys().is_ok());
        // pause_play == record -> first message.
        d.record = d.pause_play;
        let err = d.validate_hotkeys().unwrap_err();
        assert_eq!(
            err.message,
            "Sorry, you can't assign the same hotkey to 'Record' and 'Play/Pause'"
        );
        // step_by_step == pause_play (and record differs now).
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.step_by_step = d.pause_play;
        assert_eq!(
            d.validate_hotkeys().unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Step-by-step play' and 'Play/Pause'"
        );
        // step_by_step == record.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.step_by_step = d.record;
        assert_eq!(
            d.validate_hotkeys().unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Record' and 'Step-by-step play'"
        );
        // pause_play == abort_play.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_play = d.pause_play;
        assert_eq!(
            d.validate_hotkeys().unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Abort playback' and 'Play/Pause'"
        );
        // record == abort_rec.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_rec = d.record;
        assert_eq!(
            d.validate_hotkeys().unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Record' and 'Abort record'"
        );
        // Same vk but different modifiers is NOT a conflict.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_rec = chord(d.record.vk, HotkeyModifiers::ALT);
        assert!(d.validate_hotkeys().is_ok());
        // commit applies on success and leaves settings untouched on
        // conflict.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.pause_play = chord(0x70, HotkeyModifiers::CONTROL | HotkeyModifiers::SHIFT);
        let mut s = Settings::default();
        d.commit(&mut s).unwrap();
        assert_eq!(s.pause_play_key, 0x70);
        let mut d2 = SettingsDraft::from_settings(&s);
        d2.record = d2.pause_play;
        let before = serde_json::to_string(&s).unwrap();
        assert!(d2.commit(&mut s).is_err());
        assert_eq!(serde_json::to_string(&s).unwrap(), before);
    }

    #[test]
    fn validate_hotkeys_rejects_alias_vk_chords() {
        // Hand-edited alias VKs resolve to the same physical key /
        // OS grab on the Linux (X11 keysym + Wayland trigger) and
        // macOS backends: generic Shift/Control/Menu vs their
        // left-hand variants, and Print vs Snapshot. Assigning
        // both spellings to two actions must conflict like an
        // exact duplicate — registration is first-wins, so one
        // action would silently never fire.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.pause_play = chord(0x2C, HotkeyModifiers::CONTROL); // Snapshot
        d.abort_play = chord(0x2A, HotkeyModifiers::CONTROL); // Print
        assert_eq!(
            d.validate_hotkeys().unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Abort playback' and 'Play/Pause'"
        );
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.record = chord(0x10, HotkeyModifiers::CONTROL); // generic Shift
        d.pause_play = chord(0xA0, HotkeyModifiers::CONTROL); // left Shift
        assert!(d.validate_hotkeys().is_err());
        // Right-hand variants are distinct keys, not aliases.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.record = chord(0xA1, HotkeyModifiers::CONTROL); // right Shift
        d.pause_play = chord(0xA0, HotkeyModifiers::CONTROL); // left Shift
        assert!(d.validate_hotkeys().is_ok());
        // A stored alias pair left untouched still saves (unrelated
        // edits must not wedge), like a stored exact duplicate.
        let mut s = Settings::default();
        s.pause_play_key = 0x2C;
        s.pause_play_key_mod = HotkeyModifiers::CONTROL;
        s.abort_play_key = 0x2A;
        s.abort_play_key_mod = HotkeyModifiers::CONTROL;
        let mut d = SettingsDraft::from_settings(&s);
        d.spy_mode = !d.spy_mode;
        d.commit(&mut s).unwrap();
        assert_eq!(s.abort_play_key, 0x2A);
    }

    #[test]
    fn validate_hotkeys_allows_pairs_that_are_never_armed_together() {
        // Only co-armed pairs conflict: idle arms Play/Pause +
        // Record + Step-by-step, recording arms Record +
        // Abort-record, playback arms Abort-playback + Play/Pause.
        // The remaining pairs share a chord by design (the defaults
        // already give Abort-playback and Abort-record Ctrl+Q), so
        // assigning them alike must not reject.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        assert_eq!(d.abort_play, d.abort_rec, "defaults share Ctrl+Q");
        assert!(d.validate_hotkeys().is_ok());
        // Abort-playback onto Record / Step-by-step, Abort-record
        // onto Play/Pause / Step-by-step: never armed together.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_play = d.record;
        assert!(d.validate_hotkeys().is_ok());
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_play = d.step_by_step;
        assert!(d.validate_hotkeys().is_ok());
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_rec = d.pause_play;
        assert!(d.validate_hotkeys().is_ok());
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_rec = d.step_by_step;
        assert!(d.validate_hotkeys().is_ok());
    }

    #[test]
    fn settings_commit_respelling_stored_alias_conflict_still_saves() {
        // A stored alias conflict (Snapshot Play/Pause, Print
        // Abort-playback) respelled to the exact same spelling
        // arms the identical chord, so the pre-existing-conflict
        // exemption still applies instead of wedging the edit.
        let mut s = Settings::default();
        s.pause_play_key = 0x2C;
        s.pause_play_key_mod = HotkeyModifiers::CONTROL;
        s.abort_play_key = 0x2A;
        s.abort_play_key_mod = HotkeyModifiers::CONTROL;
        let mut d = SettingsDraft::from_settings(&s);
        d.abort_play = chord(0x2C, HotkeyModifiers::CONTROL);
        d.commit(&mut s).unwrap();
        assert_eq!(s.abort_play_key, 0x2C);
    }

    #[test]
    fn validate_hotkeys_allows_multiple_unbound_chords() {
        // Backspace/Delete in a HotkeyControl unbinds it (vk=0). Two
        // unbound actions cannot conflict — registration skips vk=0 —
        // so clearing e.g. Record AND Play/Pause must pass validation.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.record = HotkeyChord::EMPTY;
        d.pause_play = HotkeyChord::EMPTY;
        d.step_by_step = HotkeyChord::EMPTY;
        d.abort_play = HotkeyChord::EMPTY;
        d.abort_rec = HotkeyChord::EMPTY;
        assert!(d.validate_hotkeys().is_ok());
        // Modifier-only capture also leaves vk=0 (unbound).
        d.record = chord(0, HotkeyModifiers::CONTROL);
        d.pause_play = chord(0, HotkeyModifiers::CONTROL);
        assert!(d.validate_hotkeys().is_ok());
        // A real duplicate still conflicts.
        d.record = chord(0x52, HotkeyModifiers::CONTROL);
        d.pause_play = chord(0x52, HotkeyModifiers::CONTROL);
        assert!(d.validate_hotkeys().is_err());
    }

    #[test]
    fn settings_commit_rejects_pause_key_for_play_pause() {
        // The Pause key (VK 19) captures fine in the hotkey
        // control, but a stored PausePlayKey of 19 is reset to
        // Ctrl+P by the settings load migration — committing it
        // would work for one session and silently revert on the
        // next launch. OK must reject it (dialog stays open on
        // the Play/Pause field) and leave settings untouched,
        // whatever modifiers ride along.
        for mods in [
            HotkeyModifiers::NONE,
            HotkeyModifiers::CONTROL,
            HotkeyModifiers::CONTROL | HotkeyModifiers::ALT,
        ] {
            let mut d = SettingsDraft::from_settings(&Settings::default());
            d.pause_play = chord(0x13, mods);
            let mut s = Settings::default();
            let before = serde_json::to_string(&s).unwrap();
            let err = d.commit(&mut s).unwrap_err();
            assert_eq!(err.field, SettingsErrorField::PausePlayHotkey);
            assert!(err.message.contains("Pause key"), "{}", err.message);
            assert_eq!(serde_json::to_string(&s).unwrap(), before);
        }
        // The other actions have no load migration: the Pause
        // key stays assignable there and round-trips.
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.abort_play = chord(0x13, HotkeyModifiers::CONTROL);
        d.record = chord(0x13, HotkeyModifiers::ALT);
        let mut s = Settings::default();
        d.commit(&mut s).unwrap();
        assert_eq!(s.abort_play_key, 0x13);
        assert_eq!(s.record_key, 0x13);
    }

    #[test]
    fn settings_commit_allows_preexisting_hotkey_conflict_until_a_chord_changes() {
        // A stored config that already carries a conflicting pair
        // (hand-edited / older version) must not wedge Settings:
        // an unrelated edit saves and preserves the chords. Only
        // changing a chord into a (new) conflict rejects.
        let mut s = Settings::default();
        s.record_key = s.pause_play_key;
        s.record_key_mod = s.pause_play_key_mod;
        let mut d = SettingsDraft::from_settings(&s);
        d.spy_mode = !d.spy_mode;
        d.commit(&mut s).unwrap();
        assert_eq!(s.record_key, s.pause_play_key);
        assert_eq!(s.record_key_mod, s.pause_play_key_mod);

        // Changing Record onto the Step-by-step chord is a new
        // conflict the user just created — reject, untouched.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = d.step_by_step;
        let before = serde_json::to_string(&s).unwrap();
        assert_eq!(
            d.commit(&mut s).unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Record' and 'Step-by-step play'"
        );
        assert_eq!(serde_json::to_string(&s).unwrap(), before);

        // Changing Abort playback onto Play/Pause likewise.
        let mut d = SettingsDraft::from_settings(&s);
        d.abort_play = d.pause_play;
        assert_eq!(
            d.commit(&mut s).unwrap_err().message,
            "Sorry, you can't assign the same hotkey to 'Abort playback' and 'Play/Pause'"
        );
        assert_eq!(serde_json::to_string(&s).unwrap(), before);
    }

    #[test]
    fn settings_ok_rejects_record_or_step_moved_onto_enabled_launcher_entry() {
        // The launcher refuses to arm an enabled entry on the
        // Record / Step-by-step chord; moving either chord onto
        // an enabled entry from this dialog created the same
        // first-wins race and saved silently. A chord change into
        // the conflict rejects (dialog stays open on that field);
        // everything the launcher side exempts stays exempt here.
        let s = Settings::default(); // Record Ctrl+R, Step Ctrl+Alt+F10
        let entry = (0x71, HotkeyModifiers::CONTROL.0, true); // Ctrl+F2

        // Record moved onto the enabled entry.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = chord(0x71, HotkeyModifiers::CONTROL);
        let err = d.validate_launcher_entry_conflicts(&s, [entry]).unwrap_err();
        assert_eq!(err.field, SettingsErrorField::RecordHotkey);
        assert!(err.message.contains("'Record'"), "{}", err.message);
        assert!(err.message.contains("launcher entry"), "{}", err.message);

        // Step-by-step moved onto it, via an alias VK spelling of
        // the entry's key (generic Shift vs left Shift) and stray
        // modifier bits on the entry: same effective chord.
        let alias_entry = (0x10, HotkeyModifiers::CONTROL.0 | 0x4000, true);
        let mut d = SettingsDraft::from_settings(&s);
        d.step_by_step = chord(0xA0, HotkeyModifiers::CONTROL);
        let err = d
            .validate_launcher_entry_conflicts(&s, [alias_entry])
            .unwrap_err();
        assert_eq!(err.field, SettingsErrorField::StepByStepHotkey);
        assert!(
            err.message.contains("'Step-by-step play'"),
            "{}",
            err.message
        );

        // Win bit distinguishes: Win+Ctrl+F2 is not the entry chord.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = chord(0x71, HotkeyModifiers::CONTROL | HotkeyModifiers::WIN);
        assert!(d.validate_launcher_entry_conflicts(&s, [entry]).is_ok());

        // Disabled or unbound entries never conflict.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = chord(0x71, HotkeyModifiers::CONTROL);
        assert!(d
            .validate_launcher_entry_conflicts(&s, [(0x71, HotkeyModifiers::CONTROL.0, false)])
            .is_ok());
        assert!(d
            .validate_launcher_entry_conflicts(&s, [(0, HotkeyModifiers::CONTROL.0, true)])
            .is_ok());

        // Play/Pause moved onto the entry stays dual-use, matching
        // the launcher side's exemption.
        let mut d = SettingsDraft::from_settings(&s);
        d.pause_play = chord(0x71, HotkeyModifiers::CONTROL);
        assert!(d.validate_launcher_entry_conflicts(&s, [entry]).is_ok());

        // A stored Record chord already on the entry's chord does
        // not wedge unrelated edits while untouched — only moving
        // a chord into a conflict rejects.
        let mut stored = Settings::default();
        stored.record_key = 0x71;
        stored.record_key_mod = HotkeyModifiers::CONTROL;
        let mut d = SettingsDraft::from_settings(&stored);
        d.spy_mode = !d.spy_mode;
        assert!(d.validate_launcher_entry_conflicts(&stored, [entry]).is_ok());
        // …but moving Step-by-step onto that same entry still does.
        d.step_by_step = chord(0x71, HotkeyModifiers::CONTROL);
        assert!(d
            .validate_launcher_entry_conflicts(&stored, [entry])
            .is_err());

        // Abort-record moved onto the entry while it differs from
        // Abort-playback: no dual use covers it, and the entry
        // would hold the stop-recording chord. Reject on that
        // field. Moving Abort-playback onto the same chord too
        // restores the shared dual-use spelling and stays allowed.
        let mut d = SettingsDraft::from_settings(&s);
        d.abort_rec = chord(0x71, HotkeyModifiers::CONTROL);
        let err = d
            .validate_launcher_entry_conflicts(&s, [entry])
            .unwrap_err();
        assert_eq!(err.field, SettingsErrorField::AbortRecHotkey);
        assert!(err.message.contains("'Abort record'"), "{}", err.message);
        d.abort_play = chord(0x71, HotkeyModifiers::CONTROL);
        assert!(d.validate_launcher_entry_conflicts(&s, [entry]).is_ok());

        // Entry on the shared Ctrl+Q dual-use chord: moving only
        // Abort-playback away strands Abort-record distinct on
        // the entry's chord — that change rejects too, on the
        // field that moved.
        let shared_entry = (0x51, HotkeyModifiers::CONTROL.0, true);
        let mut d = SettingsDraft::from_settings(&s);
        d.abort_play = chord(0x55, HotkeyModifiers::CONTROL);
        let err = d
            .validate_launcher_entry_conflicts(&s, [shared_entry])
            .unwrap_err();
        assert_eq!(err.field, SettingsErrorField::AbortPlayHotkey);
        assert!(err.message.contains("'Abort record'"), "{}", err.message);

        // A stored distinct Abort-record already on the entry's
        // chord does not wedge unrelated edits while untouched.
        let mut stored = Settings::default();
        stored.abort_rec_key = 0x71;
        stored.abort_rec_key_mod = HotkeyModifiers::CONTROL;
        let mut d = SettingsDraft::from_settings(&stored);
        d.spy_mode = !d.spy_mode;
        assert!(d
            .validate_launcher_entry_conflicts(&stored, [entry])
            .is_ok());
    }

    #[test]
    fn commit_writes_hotkey_mods_as_flags() {
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.pause_play = chord(0x70, HotkeyModifiers::CONTROL | HotkeyModifiers::SHIFT);
        let mut s = Settings::default();
        d.commit(&mut s).unwrap();
        assert_eq!(s.pause_play_key, 0x70);
        assert_eq!(
            s.pause_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::SHIFT
        );
    }

    #[test]
    fn settings_commit_win_modifier_round_trips_and_conflicts() {
        // The capture control shows and assigns Win like every other
        // modifier (every backend arms it): a stored Win+Ctrl chord
        // round-trips through an unrelated OK unchanged.
        let mut s = Settings::default();
        s.pause_play_key_mod = HotkeyModifiers::CONTROL | HotkeyModifiers::WIN;
        let mut d = SettingsDraft::from_settings(&s);
        d.spy_mode = !d.spy_mode;
        d.commit(&mut s).unwrap();
        assert_eq!(
            s.pause_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::WIN,
            "unchanged chord keeps its Win modifier"
        );

        // Assigning another action the plain Ctrl chord is not a
        // conflict: the armed chords differ by Win.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = chord(s.pause_play_key, HotkeyModifiers::CONTROL);
        d.commit(&mut s).unwrap();
        assert_eq!(s.record_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(
            s.pause_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::WIN
        );

        // Assigning the same Win+Ctrl chord to another action is a
        // conflict, exactly like any duplicate chord.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = chord(
            s.pause_play_key,
            HotkeyModifiers::CONTROL | HotkeyModifiers::WIN,
        );
        assert!(d.commit(&mut s).is_err());

        // Re-capturing the Win chord without Win drops it: the new
        // chord is exactly what the capture control shows.
        let mut d = SettingsDraft::from_settings(&s);
        d.record = chord(0x71, HotkeyModifiers::CONTROL);
        d.pause_play = chord(s.pause_play_key, HotkeyModifiers::CONTROL);
        d.commit(&mut s).unwrap();
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::CONTROL);

        // A fresh Win chord assigns and persists.
        let mut d = SettingsDraft::from_settings(&s);
        d.pause_play = chord(0x70, HotkeyModifiers::WIN);
        d.commit(&mut s).unwrap();
        assert_eq!(s.pause_play_key, 0x70);
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::WIN);
    }

    /// Dialog-flow audit probe: Settings OK whose persist step fails
    /// keeps the dialog open; pressing Cancel afterwards must leave
    /// the live settings untouched (not silently apply the edit).
    #[test]
    fn settings_commit_persist_failure_rolls_back() {
        let mut s = Settings::default();
        let before = serde_json::to_string(&s).unwrap();
        let mut d = SettingsDraft::from_settings(&s);
        d.spy_mode = !d.spy_mode;
        d.number_of_playbacks_text = "42".to_string();
        let result = d.commit_and_persist(&mut s, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "read-only",
            ))
        });
        assert!(matches!(result, Err(SettingsCommitError::Persist(_))));
        assert_eq!(serde_json::to_string(&s).unwrap(), before);
        // Retry with a working persist applies the same draft.
        d.commit_and_persist(&mut s, |_| Ok(())).unwrap();
        assert_eq!(s.number_of_playbacks, 42);
        assert_ne!(serde_json::to_string(&s).unwrap(), before);
    }

    // ---------------- PromptForm -----------------------------------------

    #[test]
    fn prompt_specs_match_call_sites() {
        let find = PromptSpec::for_find("needle");
        assert_eq!(find.mode, PromptMode::String);
        // Previous query is prefilled and selected on focus; other
        // prompts neither prefill nor select-all.
        assert_eq!(find.string_value, "needle");
        assert!(find.select_all_on_focus);
        assert!(!PromptSpec::for_playback_string("msg", false).select_all_on_focus);
        assert_eq!(
            find.prompt_text,
            "Enter label, filename, window-title, coordinates, anything"
        );
        // FindCommand is the only caller setting promptForm.Text.
        assert_eq!(find.window_title, "Find command");
        // Other prompts leave the title tracking PromptText (C# setter
        // writes both lblPrompt.Text and this.Text).
        assert!(PromptSpec::for_bulk_coord_delta(true)
            .window_title
            .is_empty());
        let bulk = PromptSpec::for_bulk_coord_delta(true);
        assert_eq!(bulk.mode, PromptMode::Integer);
        assert_eq!(bulk.min_value, -2000);
        assert_eq!(bulk.max_value, 2000);
        assert!(bulk.prompt_text.contains("X-coordinate"));
        let play = PromptSpec::for_play_count();
        assert_eq!(play.ok_button_text, "Play");
        let pb = PromptSpec::for_playback_string("msg", true);
        assert_eq!(pb.mode, PromptMode::StringMultiLine);
    }

    #[test]
    fn insert_newline_at_selection_splices_and_clamps() {
        // Caret insert, selection replace (either offset order),
        // and stale offsets clamped / snapped off char interiors.
        assert_eq!(
            insert_newline_at_selection("hello", 5, 5),
            ("hello\n".to_string(), 6)
        );
        assert_eq!(
            insert_newline_at_selection("hello", 1, 4),
            ("h\no".to_string(), 2)
        );
        assert_eq!(
            insert_newline_at_selection("hello", 4, 1),
            ("h\no".to_string(), 2)
        );
        assert_eq!(
            insert_newline_at_selection("héllo", 2, 99),
            ("h\n".to_string(), 2),
            "offset inside 'é' snaps to its start, past-end clamps"
        );
        assert_eq!(
            insert_newline_at_selection("", -3, -1),
            ("\n".to_string(), 1)
        );
    }

    /// Multiline `PromptForm` (`AcceptsReturn=false`): Ctrl+Enter
    /// inserts a newline without committing, bare Enter commits;
    /// in single-line String mode Ctrl+Enter does nothing.
    #[test]
    fn prompt_ctrl_enter_inserts_newline_only_in_multiline_mode() {
        crate::ui_test_harness::run_on_ui_thread(
            prompt_ctrl_enter_inserts_newline_only_in_multiline_mode_body,
        );
    }

    fn prompt_ctrl_enter_inserts_newline_only_in_multiline_mode_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = PromptForm::new().unwrap();
        let ok = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let ok = ok.clone();
            form.on_ok(move || ok.set(ok.get() + 1));
        }
        wire_prompt_ctrl_enter(&form);
        apply_prompt_spec_to_form(
            &PromptSpec::for_playback_string("msg", true),
            &form,
        );
        form.set_string_value("hello".into());
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        fn press(form: &PromptForm, text: slint::SharedString) {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        fn release(form: &PromptForm, text: slint::SharedString) {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        let key = |form: &PromptForm, text: slint::SharedString| {
            press(form, text.clone());
            release(form, text);
            pump();
        };
        let chord = |form: &PromptForm, modifier: Key, k: Key| {
            press(form, modifier.into());
            key(form, k.into());
            release(form, modifier.into());
            pump();
        };
        key(&form, Key::End.into());
        chord(&form, Key::Control, Key::Return);
        key(&form, "x".into());
        assert_eq!(form.get_string_value().as_str(), "hello\nx");
        assert_eq!(ok.get(), 0, "Ctrl+Enter must not commit the prompt");
        // Single-line String mode: Ctrl+Enter neither inserts nor
        // commits (WinForms: no effect in a single-line TextBox).
        form.set_mode(PromptMode::String.to_i32());
        form.invoke_focus_primary();
        pump();
        key(&form, Key::End.into());
        chord(&form, Key::Control, Key::Return);
        assert_eq!(form.get_string_value().as_str(), "hello\nx");
        assert_eq!(ok.get(), 0, "Ctrl+Enter must not commit the prompt");
        // Bare Enter still commits in either mode.
        key(&form, Key::Return.into());
        assert_eq!(ok.get(), 1, "bare Enter must still commit");
        form.hide().unwrap();
    }

    #[test]
    fn spin_text_invalid_rejects_instead_of_stale_value() {
        // U2: cleared/garbage WinSpinInt text must reject on OK in
        // every misc dialog that bound only the int `value`.
        // Settings playbacks.
        let mut draft = SettingsDraft::from_settings(&Settings::default());
        draft.number_of_playbacks_text = "".into();
        let mut settings = Settings::default();
        assert!(draft.commit(&mut settings).is_err());
        draft.number_of_playbacks_text = "abc".into();
        assert!(draft.commit(&mut settings).is_err());
        draft.number_of_playbacks_text = "1,000".into(); // group sep parses
        draft.commit(&mut settings).unwrap();
        assert_eq!(settings.number_of_playbacks, 1000);

        // Bulk timeouts (destructive Reset-all path).
        let bulk = BulkTimeoutsDraft {
            mode: 0,
            milliseconds: 500,
            milliseconds_text: "".into(),
        };
        assert_eq!(bulk.validated_result(), None);
        let bulk = BulkTimeoutsDraft {
            milliseconds_text: "250".into(),
            ..bulk
        };
        assert_eq!(bulk.validated_result(), Some((DelayResetMode::All, 250)));

        // Integer prompt.
        let mut spec = PromptSpec::for_play_count();
        spec.int_text = "xyz".into();
        assert_eq!(spec.validated_int_result(), None);
        spec.int_text = "3".into();
        assert_eq!(spec.validated_int_result(), Some(3));

        // Play-X-times writes NumberOfPlaybacks, where 0 is the
        // deliberate infinite-playback sentinel: a typed negative
        // or a fraction truncating to 0 must reject like the
        // Settings spin does, not clamp/truncate into infinite
        // playback. An explicit 0 still means infinite.
        for bad in ["-5", "-1", "0.5", "-0.5"] {
            spec.int_text = bad.into();
            assert_eq!(
                spec.validated_int_result(),
                None,
                "{bad:?} must reject instead of becoming infinite (0)"
            );
        }
        spec.int_text = "0".into();
        assert_eq!(spec.validated_int_result(), Some(0));
        spec.int_text = "2.9".into();
        assert_eq!(spec.validated_int_result(), Some(2));
        // REPEAT prompt-for-count: 0 repeats is a deliberate
        // value (skip the loop), so a typed negative or fraction
        // truncating to 0 must reject instead of silently
        // skipping the loop. Explicit 0 still skips.
        let mut repeat = PromptSpec::for_playback_int("how many?", 1);
        for bad in ["-5", "-1", "0.5", "-0.5", "5-"] {
            repeat.int_text = bad.into();
            assert_eq!(
                repeat.validated_int_result(),
                None,
                "{bad:?} must reject instead of becoming 0 repeats"
            );
        }
        repeat.int_text = "0".into();
        assert_eq!(repeat.validated_int_result(), Some(0));
        repeat.int_text = "2.9".into();
        assert_eq!(repeat.validated_int_result(), Some(2));

        // Other integer prompts keep plain clamp semantics: a
        // negative bulk-coord delta is a real value, not a sentinel.
        let mut bulk = PromptSpec::for_bulk_coord_delta(true);
        bulk.int_text = "-5".into();
        assert_eq!(bulk.validated_int_result(), Some(-5));

        // Schedule Every interval; invalid text in a non-Every mode
        // (fields disabled) must not wedge OK.
        let mut draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::Every), "/tmp/x.mcr");
        draft.hours_text = "".into();
        assert_eq!(
            draft.to_spec().unwrap_err(),
            ScheduleError::InvalidNumber("Hours")
        );
        draft.hours_text = "2".into();
        draft.minutes_text = "1,000".into();
        assert_eq!(draft.to_spec().unwrap().minutes, 59); // clamped
        let mut draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::Daily), "/tmp/x.mcr");
        draft.hours_text = "garbage".into();
        assert!(draft.to_spec().is_ok());
    }

    #[test]
    fn schedule_every_and_bulk_delay_negative_or_fraction_reject() {
        // Bulk delays: 0 is a deliberate value ("reset all" to no
        // delay), so a typed negative (clamped to 0) or a fraction
        // in (0, 1) (truncated to 0) must reject instead of
        // silently zeroing every selected delay. An explicit 0
        // still applies, a fraction at or above 1 still truncates,
        // and over-max still clamps.
        for bad in ["-500", "-1", "0.5", "-0.5"] {
            let bulk = BulkTimeoutsDraft {
                mode: 0,
                milliseconds: 500,
                milliseconds_text: bad.into(),
            };
            assert_eq!(
                bulk.validated_result(),
                None,
                "bulk delay {bad:?} must reject instead of becoming 0"
            );
        }
        let bulk = |text: &str| BulkTimeoutsDraft {
            mode: 0,
            milliseconds: 500,
            milliseconds_text: text.into(),
        };
        assert_eq!(bulk("0").validated_result(), Some((DelayResetMode::All, 0)));
        assert_eq!(
            bulk("250.9").validated_result(),
            Some((DelayResetMode::All, 250))
        );
        assert_eq!(
            bulk("99999999").validated_result(),
            Some((DelayResetMode::All, BULK_MAX_MILLISECONDS))
        );

        // Schedule Every interval: a negative or sub-1 fraction in
        // either field clamped/truncated to 0, silently shortening
        // the interval (e.g. "-5" hours + 1 minute ran every
        // minute). Reject like garbage; explicit zeros, fractions
        // at or above 1, and over-max clamping keep their meanings,
        // and non-Every modes still ignore the disabled fields.
        for (hours, minutes, field) in [
            ("-5", "1", "Hours"),
            ("0.5", "1", "Hours"),
            ("-0.5", "30", "Hours"),
            ("1", "-30", "Minutes"),
            ("1", "0.5", "Minutes"),
            ("2", "-0.5", "Minutes"),
        ] {
            let mut draft =
                ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::Every), "/tmp/x.mcr");
            draft.hours_text = hours.into();
            draft.minutes_text = minutes.into();
            assert_eq!(
                draft.to_spec().unwrap_err(),
                ScheduleError::InvalidNumber(field),
                "interval {hours:?}h {minutes:?}m must reject"
            );
        }
        let mut draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::Every), "/tmp/x.mcr");
        draft.hours_text = "2.9".into();
        draft.minutes_text = "0".into();
        let spec = draft.to_spec().unwrap();
        assert_eq!((spec.hours, spec.minutes), (2, 0));
        draft.hours_text = "100".into();
        draft.minutes_text = "90".into();
        let spec = draft.to_spec().unwrap();
        assert_eq!((spec.hours, spec.minutes), (23, 59)); // clamped
        let mut draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::Daily), "/tmp/x.mcr");
        draft.hours_text = "-5".into();
        draft.minutes_text = "0.5".into();
        assert!(draft.to_spec().is_ok());
    }

    #[test]
    fn prompt_label_wraps_grows_and_elides() {
        // Short label: verbatim, one line, established height.
        assert_eq!(bounded_prompt_label("How many?"), "How many?");
        assert_eq!(prompt_label_height_px("How many?"), 15);
        // The built-in Find label alone outgrows the 292px dialog
        // unwrapped; wrapped it is two lines and the dialog grows.
        let find = bounded_prompt_label(&PromptSpec::for_find("").prompt_text);
        assert_eq!(prompt_label_height_px(&find), 30);
        // Multiline prompt text counts its lines (CRLF once).
        assert_eq!(prompt_label_height_px("a\r\nb\nc"), 45);
        // A long no-space label elides in the middle at the
        // 6-line cap: head and tail kept, cut marked, height
        // capped — never a silent clip at the dialog edge.
        let long = format!("HEAD{}TAIL", "x".repeat(5000));
        let label = bounded_prompt_label(&long);
        assert!(label.starts_with("HEAD"), "{label:.40}");
        assert!(label.ends_with("TAIL"), "{label:.40}");
        assert!(label.contains("\n\u{2026}\n"), "{label:.40}");
        assert_eq!(prompt_label_height_px(&label), 90);
        // Many short lines elide the same way.
        let many = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let label = bounded_prompt_label(&many);
        assert!(label.starts_with("line 0"), "{label:.40}");
        assert!(label.ends_with("line 49"), "{label:.40}");
        assert!(prompt_label_height_px(&label) <= 90);
    }

    #[test]
    fn prompt_label_elision_never_splits_grapheme_cluster() {
        // Head cut (3 lines x 42 chars) inside a flag pair drops
        // it whole; tail cut (2 lines x 42 chars) inside a
        // cluster starts after it, never with an orphan mark,
        // half a flag pair or a joiner-sequence remainder.
        let label = bounded_prompt_label(&format!(
            "{}\u{1f1fb}\u{1f1f3}{}",
            "x".repeat(125),
            "y".repeat(500)
        ));
        assert!(
            label.starts_with(&format!("{}\n\u{2026}\n", "x".repeat(125))),
            "{label:?}"
        );
        assert!(!label.contains('\u{1f1fb}') && !label.contains('\u{1f1f3}'));
        for (cluster, tail_fill) in [
            ("e\u{301}", 83),
            ("\u{1f1fb}\u{1f1f3}", 83),
            ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 82),
            (
                "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
                78,
            ),
        ] {
            let label = bounded_prompt_label(&format!(
                "{}{cluster}{}",
                "x".repeat(500),
                "b".repeat(tail_fill)
            ));
            assert!(
                label.ends_with(&format!("\n\u{2026}\n{}", "b".repeat(tail_fill))),
                "{cluster:?}: {label:?}"
            );
            assert!(!label.contains(cluster), "{cluster:?}: {label:?}");
        }
    }

    #[test]
    fn prompt_int_result_clamps_to_range() {
        let mut spec = PromptSpec::for_bulk_coord_delta(false);
        spec.int_value = 99999;
        assert_eq!(spec.int_result(), 2000);
        spec.int_value = -99999;
        assert_eq!(spec.int_result(), -2000);
        spec.int_value = 42;
        assert_eq!(spec.int_result(), 42);
    }

    // ---------------- ScheduleForm ---------------------------------------

    #[test]
    fn first_run_parse_format_round_trip() {
        let text = "2024-02-29  13:45";
        let dt = FirstRunDateTime::parse(text).unwrap();
        assert_eq!(dt.year, 2024);
        assert_eq!(dt.month, 2);
        assert_eq!(dt.day, 29); // leap day valid
        assert_eq!(dt.format(), text);
        // Single space also parses (tolerant input).
        assert!(FirstRunDateTime::parse("2024-01-05 09:30").is_some());
        // Invalid dates rejected.
        assert!(FirstRunDateTime::parse("2023-02-29 10:00").is_none());
        assert!(FirstRunDateTime::parse("2024-13-01 10:00").is_none());
        assert!(FirstRunDateTime::parse("2024-01-01 24:00").is_none());
        assert!(FirstRunDateTime::parse("2024-01-01 23:60").is_none());
        // Short-month days typed into the picker are invalid
        // dates, not a monthly day-31 schedule: February 30 and
        // April 31 never parse (a Monthly pick starts from a
        // real 31st and skips short months at the backend).
        assert!(FirstRunDateTime::parse("2024-02-30 10:00").is_none());
        assert!(FirstRunDateTime::parse("2024-04-31 10:00").is_none());
        assert!(FirstRunDateTime::parse("not a date").is_none());
        assert!(FirstRunDateTime::parse("2024-01-01").is_none());
        assert!(FirstRunDateTime::parse("2024-01-01 10:00 extra").is_none());
        // DateTimePicker MinDate/MaxDate defaults: 1753-01-01..9998-12-31.
        assert!(FirstRunDateTime::parse("1752-12-31 10:00").is_none());
        assert!(FirstRunDateTime::parse("9999-01-01 10:00").is_none());
        assert!(FirstRunDateTime::parse("1753-01-01 00:00").is_some());
        assert!(FirstRunDateTime::parse("9998-12-31 23:59").is_some());
        // Signed / over-padded segments are not picker text: Rust's
        // integer parse accepted them and `format()` then rewrote
        // the string, so the typed text silently changed meaning.
        for bad in [
            "+2024-+1-+1 +9:+5",
            "02024-01-01 09:05",
            "2024-001-01 09:05",
            "2024-01-01 009:05",
            "999-01-01 09:05",
            "2024-1a-01 09:05",
        ] {
            assert!(FirstRunDateTime::parse(bad).is_none(), "input {bad:?}");
        }
        // Single-digit segments stay tolerated and canonicalize.
        assert_eq!(
            FirstRunDateTime::parse("2024-1-5 9:5").unwrap().format(),
            "2024-01-05  09:05"
        );
    }

    #[test]
    fn weekday_matches_known_dates() {
        // 2024-01-01 was a Monday; 1970-01-01 Thursday.
        let mon = FirstRunDateTime {
            year: 2024,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
        };
        assert_eq!(mon.day_of_week(), 1);
        let thu = FirstRunDateTime {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
        };
        assert_eq!(thu.day_of_week(), 4);
    }

    fn spec_for(f: ScheduleFrequency) -> ScheduleSpec {
        ScheduleSpec {
            frequency: f,
            hours: 2,
            minutes: 30,
            first_run: FirstRunDateTime {
                year: 2024,
                month: 3,
                day: 15, // Friday
                hour: 9,
                minute: 5,
            },
        }
    }

    #[test]
    fn schedule_requires_saved_file_and_valid_date() {
        let spec = spec_for(ScheduleFrequency::Daily);
        assert_eq!(
            spec.validate(std::path::Path::new("")).unwrap_err(),
            ScheduleError::MissingMacroFile
        );
        assert_eq!(
            spec.validate(std::path::Path::new("   ")).unwrap_err(),
            ScheduleError::MissingMacroFile
        );
        assert!(spec.validate(std::path::Path::new("/tmp/x.mcr")).is_ok());
        // Draft with unparseable text fails; valid text round-trips.
        let mut draft = ScheduleDraft::from_spec(&spec, "/tmp/x.mcr");
        draft.first_run_text = "garbage".into();
        assert_eq!(draft.to_spec().unwrap_err(), ScheduleError::InvalidFirstRun);
        let ok = ScheduleDraft::from_spec(&spec, "/tmp/x.mcr");
        assert_eq!(ok.to_spec().unwrap(), spec);
    }

    #[test]
    fn schedule_onetime_past_pick_needs_confirmation() {
        // A one-time pick in an already-passed minute rolls
        // forward to about a minute after registration on every
        // backend, so the shell must confirm it instead of
        // silently running the macro right away. The current
        // minute (the picker default) and any future pick are
        // ordinary; recurring frequencies never need the
        // confirmation, a past first-run is their normal start
        // boundary.
        let now = FirstRunDateTime {
            year: 2026,
            month: 3,
            day: 15,
            hour: 9,
            minute: 5,
        };
        let pick = |frequency, year, month, day, hour, minute| ScheduleSpec {
            frequency,
            hours: 0,
            minutes: 1,
            first_run: FirstRunDateTime {
                year,
                month,
                day,
                hour,
                minute,
            },
        };
        use ScheduleFrequency as F;
        assert!(pick(F::OneTime, 2026, 3, 15, 9, 4).onetime_pick_is_past(now));
        assert!(pick(F::OneTime, 2026, 3, 14, 9, 5).onetime_pick_is_past(now));
        assert!(pick(F::OneTime, 2025, 3, 15, 9, 5).onetime_pick_is_past(now));
        assert!(!pick(F::OneTime, 2026, 3, 15, 9, 5).onetime_pick_is_past(now));
        assert!(!pick(F::OneTime, 2026, 3, 15, 9, 6).onetime_pick_is_past(now));
        for frequency in [F::Daily, F::Weekly, F::Monthly, F::Every] {
            assert!(
                !pick(frequency, 2020, 1, 1, 0, 0).onetime_pick_is_past(now),
                "{frequency:?}"
            );
        }
    }

    #[test]
    fn schedule_error_detail_covers_every_validation_failure() {
        // Both OK-path rejections (draft parse and the final
        // validate gate in `create_scheduled_task`) show this
        // wording; every variant must produce a non-empty,
        // specific detail so a rejection never reads as success.
        assert_eq!(
            schedule_error_detail(ScheduleError::MissingMacroFile),
            "no macro file selected"
        );
        assert_eq!(
            schedule_error_detail(ScheduleError::InvalidFirstRun),
            "first run must be yyyy-MM-dd  HH:mm"
        );
        assert_eq!(
            schedule_error_detail(ScheduleError::InvalidNumber("Hours")),
            "Invalid number in \"Hours\"."
        );
        assert_eq!(
            schedule_error_detail(ScheduleError::InvalidInterval),
            "The interval must be at least 1 minute."
        );
    }

    #[test]
    fn schedule_every_exact_hour_and_zero_interval() {
        // The store/backend represent exact-hour intervals
        // (`IntervalMinutes = 0` with hours > 0 is the stored
        // default shape), so the dialog must be able to express
        // "every 2 hours" instead of silently turning it into
        // 2h1m via a minutes floor of 1.
        let mut draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::Every), "/tmp/x.mcr");
        draft.hours_text = "2".into();
        draft.minutes_text = "0".into();
        let spec = draft.to_spec().unwrap();
        assert_eq!((spec.hours, spec.minutes), (2, 0));
        // A zero total interval is not a schedule: reject it and
        // keep the dialog open instead of registering a degenerate
        // every-minute task.
        draft.hours_text = "0".into();
        draft.minutes_text = "0".into();
        assert_eq!(draft.to_spec().unwrap_err(), ScheduleError::InvalidInterval);
        // Sub-hour intervals still work.
        draft.minutes_text = "45".into();
        let spec = draft.to_spec().unwrap();
        assert_eq!((spec.hours, spec.minutes), (0, 45));
    }

    #[test]
    fn schedule_dialog_prefills_existing_entry_round_trip() {
        use openrecorder_app::scheduler::{Frequency as F, ScheduledMacro};
        // Every frequency the dialog can create must reopen with
        // the same fields, and an unchanged OK must rewrite the
        // identical entry (no silent reset to One-time/now).
        let cases = [
            (F::Daily, 2026, 3, 15, 9, 5, 0, 1),
            (F::Weekly, 2026, 3, 18, 22, 30, 0, 1), // Wednesday
            (F::Monthly, 2026, 1, 31, 6, 0, 0, 1),  // day 31
            (F::OneTime, 2028, 2, 29, 12, 45, 0, 1), // leap day
            (F::Hourly, 2026, 3, 15, 9, 5, 2, 0),   // exact 2 hours
            (F::Hourly, 2026, 3, 15, 9, 5, 0, 45),
        ];
        for (freq, y, mo, d, h, mi, ih, im) in cases {
            let entry = ScheduledMacro::at_first_run(
                std::path::Path::new("/tmp/x.mcr"),
                freq,
                y,
                mo,
                d,
                h,
                mi,
                ih,
                im,
            );
            let spec = ScheduleSpec::from_entry(&entry);
            let draft = ScheduleDraft::from_spec(&spec, "/tmp/x.mcr");
            let spec = draft.to_spec().unwrap();
            let fr = spec.first_run;
            let rewritten = ScheduledMacro::at_first_run(
                "/tmp/x.mcr",
                freq,
                fr.year,
                fr.month,
                fr.day,
                fr.hour,
                fr.minute,
                spec.hours,
                spec.minutes,
            );
            assert_eq!(rewritten, entry, "round-trip for {freq:?}");
        }
        // Hand-edited day fields disagreeing with FirstRun: the
        // explicit DayOfWeek/DayOfMonth (what backends fire on)
        // win over the date.
        let mut entry = ScheduledMacro::at_first_run(
            std::path::Path::new("/tmp/x.mcr"),
            F::Weekly,
            2026,
            3,
            15,
            9,
            5,
            0,
            1,
        );
        entry.day_of_week = 3; // Wednesday; 2026-03-15 is a Sunday
        let spec = ScheduleSpec::from_entry(&entry);
        assert_eq!(spec.first_run.day_of_week(), 3);
        assert_eq!((spec.first_run.hour, spec.first_run.minute), (9, 5));
        let mut entry = ScheduledMacro::at_first_run(
            std::path::Path::new("/tmp/x.mcr"),
            F::Monthly,
            2026,
            2,
            10,
            9,
            5,
            0,
            1,
        );
        entry.day_of_month = 31;
        let spec = ScheduleSpec::from_entry(&entry);
        assert_eq!(spec.first_run.day, 31);
        assert!(spec.first_run.is_valid());
        // The shift is FORWARD to the stored entry's first
        // firing day, never backward below its start boundary:
        // the backends gate recurring firing on the FirstRun
        // date, so prefilling a matching day before it would
        // let an unchanged OK fire a week/month earlier than
        // the stored entry. Weekly: stored Wed 2026-03-18 with
        // DayOfWeek=Monday first fires Mon 2026-03-23, not
        // Mon 2026-03-16.
        let mut entry = ScheduledMacro::at_first_run(
            std::path::Path::new("/tmp/x.mcr"),
            F::Weekly,
            2026,
            3,
            18,
            9,
            5,
            0,
            1,
        );
        entry.day_of_week = 1; // Monday; 2026-03-18 is a Wednesday
        let spec = ScheduleSpec::from_entry(&entry);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (2026, 3, 23)
        );
        // Monthly: stored 2026-02-20 with DayOfMonth=15 first
        // fires 2026-03-15, not 2026-02-15; stored 2026-01-31
        // with DayOfMonth=30 skips February (no 30th) to
        // 2026-03-30.
        for ((y, mo, d, dom), want) in [
            ((2026, 2, 20, 15), (2026, 3, 15)),
            ((2026, 1, 31, 30), (2026, 3, 30)),
            ((2026, 2, 10, 31), (2026, 3, 31)),
        ] {
            let mut entry = ScheduledMacro::at_first_run(
                std::path::Path::new("/tmp/x.mcr"),
                F::Monthly,
                y,
                mo,
                d,
                9,
                5,
                0,
                1,
            );
            entry.day_of_month = dom;
            let spec = ScheduleSpec::from_entry(&entry);
            assert_eq!(
                (
                    spec.first_run.year,
                    spec.first_run.month,
                    spec.first_run.day
                ),
                want,
                "stored {y}-{mo}-{d} dom {dom}"
            );
        }
        // At the picker bound the first firing day can be in
        // 9999, which the picker cannot show: fall back to the
        // matching day inside Dec 9998, still valid.
        let mut entry = ScheduledMacro::at_first_run(
            std::path::Path::new("/tmp/x.mcr"),
            F::Monthly,
            9998,
            12,
            31,
            9,
            5,
            0,
            1,
        );
        entry.day_of_month = 1;
        let spec = ScheduleSpec::from_entry(&entry);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (9998, 12, 1)
        );
        assert!(spec.first_run.is_valid());
        // A zone-offset FirstRun prefills the LOCAL date the
        // backends fire on, not the date text sliced off the
        // string: when the conversion crosses midnight those
        // differ by a day, and an unchanged OK used to move
        // the schedule to the sliced day. Expected date comes
        // from the app parser so this holds in any timezone.
        let mut entry = ScheduledMacro::at_first_run(
            std::path::Path::new("/tmp/x.mcr"),
            F::OneTime,
            2099,
            6,
            10,
            0,
            30,
            0,
            1,
        );
        entry.first_run = "2099-06-10T00:30:00+14:00".into();
        let (y, mo, d) =
            openrecorder_app::scheduler::first_run_local_date(&entry.first_run).unwrap();
        let spec = ScheduleSpec::from_entry(&entry);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (y, mo, d)
        );
        assert_eq!((spec.first_run.hour, spec.first_run.minute), (0, 30));
    }

    #[test]
    fn schedule_prefill_crafted_store_values_do_not_silently_change_cadence() {
        use openrecorder_app::scheduler::{Frequency as F, ScheduledMacro};
        let entry = |freq, ih, im| {
            ScheduledMacro::at_first_run(
                std::path::Path::new("/tmp/x.mcr"),
                freq,
                2026,
                3,
                15,
                9,
                5,
                ih,
                im,
            )
        };
        // Weekly DayOfWeek outside 0..=6 fires every day on
        // every backend; prefill must keep that cadence (Daily),
        // not narrow it to Sunday on an unchanged OK.
        for dow in [-1, 7, 100, i32::MIN] {
            let mut e = entry(F::Weekly, 0, 1);
            e.day_of_week = dow;
            let spec = ScheduleSpec::from_entry(&e);
            assert_eq!(spec.frequency, ScheduleFrequency::Daily, "dow {dow}");
            assert_eq!((spec.first_run.hour, spec.first_run.minute), (9, 5));
        }
        // Interval: normalized by backend-effective total,
        // exact inside the dialog domain; past it, zero, or
        // with a negative operand stays 0h0m so OK validation
        // prompts instead of clamping to a different cadence.
        // A negative operand is refused by the backends even
        // when the other operand would make the total
        // positive, so clamping it at 0 here would turn a
        // refused entry into a running schedule on an
        // unchanged OK.
        for ((ih, im), want) in [
            ((0, 90), (1, 30)),
            ((2, 90), (3, 30)),
            ((-5, 30), (0, 0)),
            ((2, -30), (0, 0)),
            ((23, 59), (23, 59)),
            ((24, 0), (0, 0)),
            ((100, 30), (0, 0)),
            ((i32::MAX, i32::MAX), (0, 0)),
            ((0, 0), (0, 0)),
            ((-3, -30), (0, 0)),
        ] {
            let spec = ScheduleSpec::from_entry(&entry(F::Hourly, ih, im));
            assert_eq!((spec.hours, spec.minutes), want, "interval {ih}h{im}m");
        }
        let spec = ScheduleSpec::from_entry(&entry(F::Hourly, 24, 0));
        let draft = ScheduleDraft::from_spec(&spec, "/tmp/x.mcr");
        assert_eq!(draft.to_spec().unwrap_err(), ScheduleError::InvalidInterval);
        // OneTime FirstRun the backends accept but the picker
        // cannot show clamps to the picker bound, never today:
        // far-future stays far-future, ancient stays past (so
        // the past-pick confirmation fires on OK).
        let mut e = entry(F::OneTime, 0, 1);
        e.first_run = "9999-06-10T09:05:00".into();
        let spec = ScheduleSpec::from_entry(&e);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (9998, 6, 10)
        );
        e.first_run = "1700-06-10T09:05:00".into();
        let spec = ScheduleSpec::from_entry(&e);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (1753, 6, 10)
        );
        assert!(spec.onetime_pick_is_past(FirstRunDateTime::now()));
        e.first_run = "1752-02-29T09:05:00".into();
        let spec = ScheduleSpec::from_entry(&e);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (1753, 2, 28)
        );
        assert!(spec.first_run.is_valid());
        // Weekly date at a picker bound shifting to the stored
        // weekday stays a valid picker date with that weekday.
        for first_run in ["9998-12-31T09:05:00", "1753-01-01T09:05:00"] {
            for dow in 0..=6 {
                let mut e = entry(F::Weekly, 0, 1);
                e.first_run = first_run.into();
                e.day_of_week = dow;
                let spec = ScheduleSpec::from_entry(&e);
                assert!(spec.first_run.is_valid(), "{first_run} dow {dow}");
                assert_eq!(spec.first_run.day_of_week(), dow as u32);
            }
        }
        // Monthly day clamps like the backends (1..=31).
        for (dom, want_day) in [(0, 1), (-5, 1), (40, 31)] {
            let mut e = entry(F::Monthly, 0, 1);
            e.day_of_month = dom;
            let spec = ScheduleSpec::from_entry(&e);
            assert_eq!(spec.first_run.day, want_day, "dom {dom}");
            assert!(spec.first_run.is_valid());
        }
        // Crafted Time clamps/defaults exactly like parse_time,
        // which is what the backends fire on.
        for (time, want) in [("25:99", (23, 59)), ("-5:-5", (0, 0)), ("garbage", (9, 0))] {
            let mut e = entry(F::Daily, 0, 1);
            e.time = time.into();
            let spec = ScheduleSpec::from_entry(&e);
            assert_eq!((spec.first_run.hour, spec.first_run.minute), want, "{time}");
        }
        // A FirstRun plainly stating a date that does not
        // exist is refused by the backends (never fires);
        // prefilling today would turn it into a running
        // schedule on an unchanged OK. It prefills the far
        // picker bound instead — visibly not a real pick, and
        // an unchanged OK still does not fire in practice.
        for freq in [F::Daily, F::Weekly, F::Monthly, F::OneTime, F::Hourly] {
            let mut e = entry(freq, 0, 30);
            e.first_run = "2099-02-30T09:05:00".into();
            let spec = ScheduleSpec::from_entry(&e);
            assert!(spec.first_run.is_valid(), "{freq:?}");
            assert_eq!(spec.first_run.year, 9998, "{freq:?} refused FirstRun");
        }
        // A recurring FirstRun past the picker range is a
        // far-future start boundary the backends honour;
        // prefilling today would start it tomorrow on an
        // unchanged OK. Clamp to the picker bound like the
        // OneTime case above.
        let mut e = entry(F::Daily, 0, 1);
        e.first_run = "9999-06-10T09:05:00".into();
        let spec = ScheduleSpec::from_entry(&e);
        assert_eq!(
            (
                spec.first_run.year,
                spec.first_run.month,
                spec.first_run.day
            ),
            (9998, 6, 10)
        );
        // Non-date garbage keeps the today fallback: the
        // backends treat it as no picked boundary, so the
        // schedule does fire at the next slot.
        let mut e = entry(F::Daily, 0, 1);
        e.first_run = "garbage".into();
        let spec = ScheduleSpec::from_entry(&e);
        assert!(spec.first_run.is_valid());
        assert_ne!(spec.first_run.year, 9998);
    }

    #[test]
    fn schedule_prefill_batch_lookup_maps_to_dialog_spec() {
        use openrecorder_app::scheduler::{
            matching_scheduled_entry, Frequency as F, ScheduledMacro,
        };
        // The dialog-open prefill path: one batch identity lookup
        // in the app scheduler, mapped to dialog state. (Probe
        // batching, unknown = not-the-same and no verdict caching
        // across opens are pinned by the app scheduler tests.)
        let prefill = |entries: &[ScheduledMacro], path: &str| {
            matching_scheduled_entry(entries, std::path::Path::new(path))
                .map(ScheduleSpec::from_entry)
        };
        let other_dir = ScheduledMacro::at_first_run(
            std::path::Path::new("/other/x.mcr"),
            F::Daily,
            2026,
            3,
            15,
            9,
            5,
            0,
            1,
        );
        let mine = ScheduledMacro::at_first_run(
            std::path::Path::new("/tmp/x.mcr"),
            F::Weekly,
            2026,
            3,
            18,
            22,
            30,
            0,
            1,
        );
        let entries = vec![other_dir, mine];
        // Same basename in another folder must not prefill.
        assert!(prefill(&entries[..1], "/tmp/x.mcr").is_none());
        let spec = prefill(&entries, "/tmp/x.mcr").unwrap();
        assert_eq!(spec.frequency, ScheduleFrequency::Weekly);
        assert_eq!((spec.first_run.hour, spec.first_run.minute), (22, 30));
        assert!(prefill(&entries, "/tmp/never.mcr").is_none());
        assert!(prefill(&[], "/tmp/x.mcr").is_none());
        // `./` and `sub/../` spellings of the stored file prefill
        // its schedule instead of opening on fresh defaults (the
        // file need not exist: normalized-spelling fallback).
        for spelling in ["/tmp/./x.mcr", "/tmp/sub/../x.mcr"] {
            let spec =
                prefill(&entries, spelling).unwrap_or_else(|| panic!("{spelling} must prefill"));
            assert_eq!(spec.frequency, ScheduleFrequency::Weekly);
            assert_eq!((spec.first_run.hour, spec.first_run.minute), (22, 30));
        }
        // A symlink under another basename is the same file too.
        #[cfg(unix)]
        {
            let dir =
                std::env::temp_dir().join(format!("or_ui_sched_prefill_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let real = dir.join("real.mcr");
            std::fs::write(&real, "DELAY : 1\n").unwrap();
            let alias = dir.join("alias.mcr");
            std::os::unix::fs::symlink(&real, &alias).unwrap();
            let entries = vec![ScheduledMacro::at_first_run(
                &real,
                F::Daily,
                2026,
                3,
                15,
                9,
                5,
                0,
                1,
            )];
            let spec =
                prefill(&entries, alias.to_str().unwrap()).expect("symlink spelling must prefill");
            assert_eq!(spec.frequency, ScheduleFrequency::Daily);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn schedule_ok_validates_pending_picker_text_not_stale_value() {
        // Untouched picker: buffer holds the canonical value text.
        let spec = spec_for(ScheduleFrequency::OneTime);
        let mut draft = ScheduleDraft::from_spec(&spec, "/tmp/x.mcr");
        draft.first_run_text = resolve_first_run_text("2024-03-15  09:05");
        assert_eq!(draft.to_spec().unwrap(), spec);
        // Typed a different valid date, pressed Enter/OK before the
        // picker commit ran: the typed date must be scheduled, not
        // the stale value properties.
        draft.first_run_text = resolve_first_run_text("2025-01-02  03:04");
        let typed = draft.to_spec().unwrap();
        assert_eq!(
            typed.first_run,
            FirstRunDateTime {
                year: 2025,
                month: 1,
                day: 2,
                hour: 3,
                minute: 4,
            }
        );
        // Typed garbage / cleared the field: validation must fail so
        // the dialog stays open, never silently schedule the old date.
        for bad in ["garbage", "", "2025-13-02  03:04"] {
            draft.first_run_text = resolve_first_run_text(bad);
            assert_eq!(
                draft.to_spec().unwrap_err(),
                ScheduleError::InvalidFirstRun,
                "pending text {bad:?} must not fall back to the stale value"
            );
        }
    }

    #[test]
    fn schedule_focus_loss_commit_keeps_invalid_text_for_ok_validation() {
        // Mouse OK sequence: typing an invalid date, then pressing
        // OK moves focus to the button, firing the picker's
        // focus-loss commit BEFORE the click. The commit must not
        // restore the old value into the buffer — the click would
        // then schedule the old date silently. It reports no value
        // to write, the buffer keeps the typed text, and the OK
        // draft fails validation (dialog stays open with a warning).
        let spec = spec_for(ScheduleFrequency::OneTime);
        for bad in [
            "2025-02-31  09:05", // February 31st does not exist
            "2025-02-29  09:05", // 2025 is not a leap year
            "2025-03-15  24:00", // hour out of range
            "2025-03-15  09:60", // minute out of range
            "",                  // cleared field
        ] {
            assert_eq!(first_run_commit_value(bad), None, "commit of {bad:?}");
            let mut draft = ScheduleDraft::from_spec(&spec, "/tmp/x.mcr");
            draft.first_run_text = resolve_first_run_text(bad);
            assert_eq!(
                draft.to_spec().unwrap_err(),
                ScheduleError::InvalidFirstRun,
                "OK after focus-loss commit of {bad:?} must fail, not schedule the old date"
            );
        }
        // A valid typed date still commits to the value properties,
        // leap day included.
        let dt = first_run_commit_value("2028-02-29  09:05").unwrap();
        assert_eq!(dt.format(), "2028-02-29  09:05");
    }

    /// Clicking the calendar dropdown button must move keyboard
    /// focus into the picker field (the desktop control takes focus
    /// on mouse-down, like the combo caret does): the calendar keys
    /// live on the field, while the dialog scope suppresses its own
    /// Escape/Enter while the popup is open. Without the focus move,
    /// opening the calendar from another focused control left
    /// Escape dead (neither closing the popup nor cancelling) and
    /// Enter activating the previously focused button instead of
    /// committing the focus day.
    #[test]
    fn schedule_calendar_dropdown_click_keeps_dialog_keyboard() {
        // Real-component body: run it on the shared UI thread
        // (see ui_test_harness) so the Slint platform/event
        // loop is initialized once for the whole suite.
        crate::ui_test_harness::run_on_ui_thread(
            schedule_calendar_dropdown_click_keeps_dialog_keyboard_body,
        );
    }

    fn schedule_calendar_dropdown_click_keeps_dialog_keyboard_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = ScheduleForm::new().unwrap();
        let ok = std::rc::Rc::new(std::cell::Cell::new(0));
        let cancel = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let ok = ok.clone();
            form.on_ok(move || ok.set(ok.get() + 1));
            let cancel = cancel.clone();
            form.on_cancel(move || cancel.set(cancel.get() + 1));
        }
        let draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::OneTime), "/tmp/x.mcr");
        apply_schedule_draft_to_form(&draft, &form);
        form.show().unwrap();
        pump();
        // Focus starts on OK, not in the picker field.
        form.invoke_focus_primary();
        pump();
        // Click the picker's dropdown button (picker at client
        // 242,74 149x20, button is its rightmost 20px; +32px caption).
        let pos = slint::LogicalPosition::new(381.0, 116.0);
        form.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        form.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        pump();
        let key = |form: &ScheduleForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // The field owns focus now: Right moves the calendar focus
        // day (15th -> 16th) and Enter commits it and closes the
        // popup instead of activating OK.
        key(&form, Key::RightArrow);
        key(&form, Key::Return);
        assert_eq!(
            form.get_first_run_day(),
            16,
            "Enter must commit the calendar focus day after a dropdown click"
        );
        assert_eq!(
            ok.get(),
            0,
            "Enter must not activate OK while the calendar is open"
        );
        // Popup closed by the commit: Escape reaches the dialog
        // scope again and cancels.
        key(&form, Key::Escape);
        assert_eq!(
            cancel.get(),
            1,
            "Escape must cancel after the calendar closes"
        );
        form.hide().unwrap();
    }

    /// Tabbing out of the picker field while its calendar is open
    /// must close the calendar (the desktop control closes it when
    /// focus leaves, like the combo dropdown): the calendar keys
    /// live on the field, while the dialog scope suppresses its own
    /// Escape/Enter for as long as the popup is open. Without the
    /// close, Tab left the popup open under another focused control
    /// and Escape went dead — neither closing the popup nor
    /// cancelling the dialog.
    #[test]
    fn schedule_calendar_tab_away_keeps_dialog_keyboard() {
        // Real-component body: run it on the shared UI thread
        // (see ui_test_harness) so the Slint platform/event
        // loop is initialized once for the whole suite.
        crate::ui_test_harness::run_on_ui_thread(
            schedule_calendar_tab_away_keeps_dialog_keyboard_body,
        );
    }

    fn schedule_calendar_tab_away_keeps_dialog_keyboard_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = ScheduleForm::new().unwrap();
        let cancel = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let cancel = cancel.clone();
            form.on_cancel(move || cancel.set(cancel.get() + 1));
        }
        let draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::OneTime), "/tmp/x.mcr");
        apply_schedule_draft_to_form(&draft, &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        // Open the calendar from the dropdown button (picker at
        // client 242,74 149x20, button is its rightmost 20px;
        // +32px caption); the field owns focus now.
        let pos = slint::LogicalPosition::new(381.0, 116.0);
        form.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        form.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        pump();
        let key = |form: &ScheduleForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // Tab moves focus out of the field to the next tab stop;
        // the calendar must close with the focus loss, so Escape
        // reaches the dialog scope again and cancels (and the
        // focus day is discarded, not committed).
        key(&form, Key::Tab);
        key(&form, Key::Escape);
        assert_eq!(
            cancel.get(),
            1,
            "Escape must cancel after tabbing out of the open calendar"
        );
        assert_eq!(
            form.get_first_run_day(),
            15,
            "tabbing away must not commit a calendar focus day"
        );
        form.hide().unwrap();
    }

    /// A calendar pick must reach the draft the OK handler
    /// schedules. The picker field owns focus throughout the
    /// calendar interaction, and `sync-edit-text` deliberately
    /// does not overwrite the buffer of a focused field (that
    /// protects typed text) — so a pick that only writes the
    /// y/m/d value properties leaves the buffer holding the
    /// previous date, and OK (which validates the buffer
    /// The calendar toggle keys are exact chords, like the combo
    /// dropdown's: bare F4 and Alt+Down toggle, but Alt+F4 (close
    /// window), Ctrl+F4 and Ctrl/Shift+Alt+Down are not the
    /// picker's keys and must fall through. The picker matched
    /// F4 with any modifiers and Alt+Down with any extra
    /// modifiers, so Alt+F4 with the first-run field focused
    /// opened the calendar instead of closing the dialog, and
    /// Ctrl+Alt+Down toggled it too.
    #[test]
    fn schedule_calendar_modified_f4_does_not_toggle() {
        crate::ui_test_harness::run_on_ui_thread(
            schedule_calendar_modified_f4_does_not_toggle_body,
        );
    }

    fn schedule_calendar_modified_f4_does_not_toggle_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = ScheduleForm::new().unwrap();
        let cancel = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let cancel = cancel.clone();
            form.on_cancel(move || cancel.set(cancel.get() + 1));
        }
        let draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::OneTime), "/tmp/x.mcr");
        apply_schedule_draft_to_form(&draft, &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        // Open the calendar from the dropdown button (picker at
        // client 242,74 149x20, button is its rightmost 20px;
        // +32px caption) so the field owns focus, then close it
        // with Escape; the field keeps focus throughout.
        let pos = slint::LogicalPosition::new(381.0, 116.0);
        form.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        form.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        pump();
        let press = |form: &ScheduleForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            pump();
        };
        let release = |form: &ScheduleForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        let key = |form: &ScheduleForm, k: Key| {
            press(form, k);
            release(form, k);
        };
        key(&form, Key::Escape);
        assert_eq!(cancel.get(), 0, "Escape closes the open calendar only");
        // Bare F4 still opens; Escape closes it again.
        key(&form, Key::F4);
        key(&form, Key::Escape);
        assert_eq!(cancel.get(), 0, "bare F4 must open the calendar");
        // Alt+Down still opens; Escape closes it again.
        press(&form, Key::Alt);
        key(&form, Key::DownArrow);
        release(&form, Key::Alt);
        key(&form, Key::Escape);
        assert_eq!(cancel.get(), 0, "Alt+Down must open the calendar");
        // Ctrl+Alt+Down must not open: the following bare F4 is
        // then the opener, so Escape closes the calendar instead
        // of cancelling. (If Ctrl+Alt+Down had opened it, F4
        // would have closed it and Escape would cancel.)
        press(&form, Key::Control);
        press(&form, Key::Alt);
        key(&form, Key::DownArrow);
        release(&form, Key::Alt);
        release(&form, Key::Control);
        key(&form, Key::F4);
        key(&form, Key::Escape);
        assert_eq!(
            cancel.get(),
            0,
            "Ctrl+Alt+Down must not toggle the calendar"
        );
        // Alt+F4 must not open either: it falls through (the OS
        // closes the window on a real desktop), so Escape reaches
        // the dialog scope and cancels.
        press(&form, Key::Alt);
        key(&form, Key::F4);
        release(&form, Key::Alt);
        key(&form, Key::Escape);
        assert_eq!(
            cancel.get(),
            1,
            "Alt+F4 must not open the calendar instead of closing"
        );
        form.hide().unwrap();
    }

    /// verbatim) silently schedules that previous date instead
    /// of the picked one. Both commit paths are pinned:
    /// keyboard (arrows + Enter) and a day-cell click.
    #[test]
    fn schedule_calendar_pick_reaches_ok_draft() {
        crate::ui_test_harness::run_on_ui_thread(schedule_calendar_pick_reaches_ok_draft_body);
    }

    fn schedule_calendar_pick_reaches_ok_draft_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = ScheduleForm::new().unwrap();
        // The shell's focus-loss commit, wired as in
        // `open_schedule_dialog`: a good parse writes the value
        // properties, a bad one leaves the buffer as typed.
        {
            let weak = form.as_weak();
            form.on_first_run_commit(move |text| {
                let Some(form) = weak.upgrade() else { return };
                if let Some(dt) = first_run_commit_value(&text) {
                    form.set_first_run_year(dt.year);
                    form.set_first_run_month(dt.month as i32);
                    form.set_first_run_day(dt.day as i32);
                    form.set_first_run_hour(dt.hour as i32);
                    form.set_first_run_minute(dt.minute as i32);
                }
            });
        }
        let draft = ScheduleDraft::from_spec(&spec_for(ScheduleFrequency::OneTime), "/tmp/x.mcr");
        apply_schedule_draft_to_form(&draft, &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let click = |form: &ScheduleForm, x: f32, y: f32| {
            let pos = slint::LogicalPosition::new(x, y);
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Left,
            });
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Left,
            });
            pump();
        };
        let key = |form: &ScheduleForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // Keyboard commit: open the calendar (dropdown button at
        // client 371..391,74..94; +32px caption), Right moves
        // the focus day 15th -> 16th, Enter commits it. The
        // draft OK would schedule must carry the 16th, not the
        // buffer's previous 15th.
        click(&form, 381.0, 116.0);
        key(&form, Key::RightArrow);
        key(&form, Key::Return);
        assert_eq!(form.get_first_run_day(), 16);
        let spec = schedule_draft_from_form(&form).to_spec().unwrap();
        assert_eq!(
            spec.first_run.day, 16,
            "keyboard calendar pick must reach the OK draft"
        );
        // Day-cell click: reopen and click 2024-03-20 (March
        // 2024 starts on a Friday, so the 20th is grid row 3,
        // column 3; cells are 21x19 at client x=242, y=130,
        // +32px caption). Clicking OK afterwards moves focus
        // out of the field first, firing the focus-loss commit
        // of whatever buffer remains — it must not resurrect
        // the pre-pick date either.
        click(&form, 381.0, 116.0);
        click(&form, 315.0, 228.0);
        assert_eq!(form.get_first_run_day(), 20);
        // OK button centre (client 257..332,214..237; +32px
        // caption) — no on_ok handler is wired, the click only
        // moves focus like the real OK path's first step.
        click(&form, 294.0, 257.0);
        let spec = schedule_draft_from_form(&form).to_spec().unwrap();
        assert_eq!(
            spec.first_run.day, 20,
            "day-cell calendar pick must reach the OK draft"
        );
        form.hide().unwrap();
    }

    // ---------------- WelcomeForm ----------------------------------------

    #[test]
    fn welcome_recent_files_capped_at_five() {
        let files: Vec<PathBuf> = (0..8)
            .map(|i| PathBuf::from(format!("f{i}.mcr")))
            .collect();
        let draft = WelcomeDraft::from_recent_files(&files);
        assert_eq!(draft.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(draft.recent_files[0].as_path(), std::path::Path::new("f0.mcr"));
    }

    /// The recent-files ListBox must answer the native list keys
    /// beyond Up/Down: Home/End jump to the first/last entry and
    /// PageUp/PageDown move by a page, each firing
    /// SelectedIndexChanged (which opens the file) like the
    /// arrows do. Without them those keys fall through dead
    /// while the list owns focus.
    #[test]
    fn welcome_recent_list_home_end_page_keys_pick() {
        crate::ui_test_harness::run_on_ui_thread(welcome_recent_list_home_end_page_keys_pick_body);
    }

    fn welcome_recent_list_home_end_page_keys_pick_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = WelcomeForm::new().unwrap();
        let picked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let picked = picked.clone();
            form.on_recent_picked(move |i| picked.borrow_mut().push(i));
        }
        let files: Vec<PathBuf> = (0..5)
            .map(|i| PathBuf::from(format!("f{i}.mcr")))
            .collect();
        apply_welcome_draft_to_form(&WelcomeDraft::from_recent_files(&files), &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let key = |form: &WelcomeForm, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // Tab from the Record button into the recent list.
        key(&form, Key::Tab);
        key(&form, Key::End);
        assert_eq!(
            picked.borrow().as_slice(),
            [4],
            "End must pick the last recent file"
        );
        key(&form, Key::Home);
        assert_eq!(
            picked.borrow().as_slice(),
            [4, 0],
            "Home must pick the first recent file"
        );
        // The 56px box shows 4 rows at the default size, so a
        // page down from the first entry lands on the last.
        key(&form, Key::PageDown);
        assert_eq!(
            picked.borrow().as_slice(),
            [4, 0, 4],
            "PageDown must move the pick by a page"
        );
        key(&form, Key::PageUp);
        assert_eq!(
            picked.borrow().as_slice(),
            [4, 0, 4, 0],
            "PageUp must move the pick back by a page"
        );
        form.hide().unwrap();
    }

    /// Deactivation mid thumb-drag on the recent-list scrollbar
    /// must end the drag (command-list sibling): Slint keeps the
    /// thumb TouchArea pressed across deactivation and the
    /// button-up lands in the other app, so plain movement after
    /// Alt+Tab back kept dragging the thumb with no button held.
    /// The scroll row is private, so it is read back through
    /// which file a click on the first visible row picks.
    #[test]
    fn welcome_scrollbar_thumb_drag_stops_on_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            welcome_scrollbar_thumb_drag_stops_on_deactivation_body,
        );
    }

    fn welcome_scrollbar_thumb_drag_stops_on_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = WelcomeForm::new().unwrap();
        let picked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let picked = picked.clone();
            form.on_recent_picked(move |i| picked.borrow_mut().push(i));
        }
        let files: Vec<PathBuf> = (0..5)
            .map(|i| PathBuf::from(format!("f{i}.mcr")))
            .collect();
        apply_welcome_draft_to_form(&WelcomeDraft::from_recent_files(&files), &form);
        form.show().unwrap();
        pump();
        // List box at client (200,28) 174x56 plus the 32px
        // caption: window y 60..116, scrollbar x 357..374, thumb
        // y ~77..95 at scroll row 0 (4 of 5 rows visible).
        let press = |form: &WelcomeForm, x: f32, y: f32| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let release = |form: &WelcomeForm, x: f32, y: f32| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let moved = |form: &WelcomeForm, x: f32, y: f32| {
            form.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, y),
            });
            pump();
        };
        // Drag the thumb to the bottom: scroll row 0 -> 1.
        press(&form, 365.0, 85.0);
        moved(&form, 365.0, 95.0);
        // Deactivate mid-drag; the button-up is never delivered.
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        pump();
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        pump();
        // Plain movement back to the top must not drag the
        // thumb (and the scroll row) back to 0.
        moved(&form, 365.0, 78.0);
        release(&form, 365.0, 78.0);
        // First visible row is f1 while scrolled by one.
        press(&form, 250.0, 67.0);
        release(&form, 250.0, 67.0);
        assert_eq!(
            picked.borrow().as_slice(),
            [1],
            "thumb drag must not resume after deactivation"
        );
        form.hide().unwrap();
    }

    /// Deactivation mid button-press must cancel the press:
    /// Slint keeps the button TouchArea pressed across
    /// deactivation (no pointer cancel, button-up in the other
    /// app), so the face kept painting pressed on hover after
    /// Alt+Tab back and a release over the button fired it
    /// with no fresh press. The press focuses the button's
    /// key scope, so deactivation is delivered there. Covers
    /// the shared DlgButton (Close) and the Welcome Record
    /// button copy; the pressed paint itself is not readable
    /// from Rust, so activation is the observable half of the
    /// same latch.
    #[test]
    fn button_press_does_not_survive_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            button_press_does_not_survive_deactivation_body,
        );
    }

    fn button_press_does_not_survive_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = WelcomeForm::new().unwrap();
        let record = std::rc::Rc::new(std::cell::Cell::new(0));
        let closed = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let record = record.clone();
            form.on_record(move || record.set(record.get() + 1));
        }
        {
            let closed = closed.clone();
            form.on_closed(move || closed.set(closed.get() + 1));
        }
        form.show().unwrap();
        pump();
        // Record button client (12,12) 175x72, Close DlgButton
        // client (299,102) 75x23; +32px caption.
        let press = |form: &WelcomeForm, x: f32, y: f32| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let release = |form: &WelcomeForm, x: f32, y: f32| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let deactivate_cycle = |form: &WelcomeForm| {
            form.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(false));
            pump();
            form.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            pump();
        };
        // Press Record, Alt+Tab away and back, release over it
        // with no fresh press: must not fire.
        press(&form, 99.0, 80.0);
        deactivate_cycle(&form);
        release(&form, 99.0, 80.0);
        assert_eq!(
            record.get(),
            0,
            "stale release after deactivation must not fire Record"
        );
        // Press Close, deactivate, then a FRESH press after
        // returning (no intervening release) still clicks once.
        press(&form, 336.0, 145.0);
        deactivate_cycle(&form);
        press(&form, 336.0, 145.0);
        release(&form, 336.0, 145.0);
        assert_eq!(
            closed.get(),
            1,
            "fresh press after deactivation must still fire Close"
        );
        // Normal press/release is unchanged.
        press(&form, 99.0, 80.0);
        release(&form, 99.0, 80.0);
        assert_eq!(record.get(), 1, "normal Record click must fire");
        form.hide().unwrap();
    }

    /// Deactivation mid checkbox-press must cancel the press,
    /// like the button latch above: checkbox/radio/link have
    /// no pressed paint, but their TouchArea still considers
    /// a release after Alt+Tab back a click, so the box
    /// toggled (radio selected / link fired) with no fresh
    /// press. The press focuses the control's key scope, so
    /// deactivation is delivered there. Covers the shared
    /// DlgCheckBox (Welcome "Don't show this at startup");
    /// DlgRadioButton/QuestionLink and the Win* copies in
    /// misc_widgets share the same latch shape.
    #[test]
    fn checkbox_press_does_not_survive_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            checkbox_press_does_not_survive_deactivation_body,
        );
    }

    fn checkbox_press_does_not_survive_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = WelcomeForm::new().unwrap();
        form.show().unwrap();
        pump();
        // cbDisable client (12,106) 17px tall; +32px caption.
        let press = |form: &WelcomeForm| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(20.0, 146.0),
                button: PointerEventButton::Left,
            });
            pump();
        };
        let release = |form: &WelcomeForm| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(20.0, 146.0),
                button: PointerEventButton::Left,
            });
            pump();
        };
        assert!(!form.get_disable_startup());
        // Press, Alt+Tab away and back, release over it with
        // no fresh press: must not toggle.
        press(&form);
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        pump();
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        pump();
        release(&form);
        assert!(
            !form.get_disable_startup(),
            "stale release after deactivation must not toggle the checkbox"
        );
        // A fresh press after returning (no intervening
        // release was needed above; this press is new) still
        // toggles once, and a normal click toggles back.
        press(&form);
        release(&form);
        assert!(
            form.get_disable_startup(),
            "fresh press after deactivation must still toggle the checkbox"
        );
        press(&form);
        release(&form);
        assert!(
            !form.get_disable_startup(),
            "normal checkbox click must toggle back"
        );
        form.hide().unwrap();
    }

    /// The recent-files ListBox must answer native type-ahead:
    /// printable chars typed in quick succession accumulate a
    /// case-insensitive prefix and pick the matching entry
    /// (firing SelectedIndexChanged like the arrows), repeating
    /// one character cycles its matches, and the buffer resets
    /// after a pause. Without it typed letters fall through dead
    /// while the list owns focus, unlike the command list and
    /// the launcher list.
    #[test]
    fn welcome_recent_list_type_ahead_picks() {
        crate::ui_test_harness::run_on_ui_thread(welcome_recent_list_type_ahead_picks_body);
    }

    fn welcome_recent_list_type_ahead_picks_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = WelcomeForm::new().unwrap();
        let picked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let picked = picked.clone();
            form.on_recent_picked(move |i| picked.borrow_mut().push(i));
        }
        let files: Vec<PathBuf> = ["alpine.mcr", "alpha.mcr", "Beta.mcr", "gamma.mcr"]
            .iter()
            .map(PathBuf::from)
            .collect();
        apply_welcome_draft_to_form(&WelcomeDraft::from_recent_files(&files), &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let key = |form: &WelcomeForm, text: &str| {
            form.window().dispatch_event(WindowEvent::KeyPressed {
                text: text.into(),
            });
            form.window().dispatch_event(WindowEvent::KeyReleased {
                text: text.into(),
            });
            pump();
        };
        // Tab from the Record button into the recent list.
        key(&form, slint::SharedString::from(Key::Tab).as_str());
        // Prefix accumulates: a -> alpine, al/alp stay, alph
        // narrows to alpha.
        key(&form, "a");
        key(&form, "l");
        key(&form, "p");
        key(&form, "h");
        assert_eq!(
            picked.borrow().as_slice(),
            [0, 0, 0, 1],
            "typed prefix must accumulate and narrow the pick"
        );
        // "alphb" matches nothing: fall back to a fresh
        // case-insensitive single-char search after the pick.
        key(&form, "B");
        assert_eq!(
            picked.borrow().as_slice(),
            [0, 0, 0, 1, 2],
            "unmatched extension must fall back to the typed char"
        );
        // After the ~1s pause the buffer is gone: "a" searches
        // fresh (wrapping to alpine), and repeating it cycles
        // through the a-entries instead of extending to "aa".
        std::thread::sleep(std::time::Duration::from_millis(1100));
        pump();
        key(&form, "a");
        key(&form, "a");
        key(&form, "a");
        assert_eq!(
            picked.borrow().as_slice(),
            [0, 0, 0, 1, 2, 0, 1, 0],
            "buffer must reset after a pause and repeated char must cycle"
        );
        form.hide().unwrap();
    }

    /// The recent-files ListBox keys are bare keys, like the
    /// settings-tab / radio-group / spin / track-bar keys: a
    /// modified chord is not the bare key. Ctrl/Alt/Shift/Win +
    /// Up/Down/Home/End/PageUp/PageDown used to move the pick —
    /// and because selection opens the file and closes the
    /// dialog, e.g. Alt+Down or Win+Down opened a recent macro
    /// instead of falling through. (Single-select list: there is
    /// no Shift/Ctrl selection to extend, unlike the command
    /// list.) Type-ahead already required no Ctrl/Alt/Meta.
    #[test]
    fn welcome_recent_list_modified_chords_do_not_pick() {
        crate::ui_test_harness::run_on_ui_thread(
            welcome_recent_list_modified_chords_do_not_pick_body,
        );
    }

    fn welcome_recent_list_modified_chords_do_not_pick_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = WelcomeForm::new().unwrap();
        let picked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let picked = picked.clone();
            form.on_recent_picked(move |i| picked.borrow_mut().push(i));
        }
        let files: Vec<PathBuf> = (0..5)
            .map(|i| PathBuf::from(format!("f{i}.mcr")))
            .collect();
        apply_welcome_draft_to_form(&WelcomeDraft::from_recent_files(&files), &form);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        fn press(form: &WelcomeForm, k: Key) {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
        }
        fn release(form: &WelcomeForm, k: Key) {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
        }
        let key = |form: &WelcomeForm, k: Key| {
            press(form, k);
            release(form, k);
            pump();
        };
        let chord = |form: &WelcomeForm, modifier: Key, k: Key| {
            press(form, modifier);
            key(form, k);
            release(form, modifier);
            pump();
        };
        // Tab from the Record button into the recent list.
        key(&form, Key::Tab);
        for modifier in [Key::Control, Key::Alt, Key::Shift, Key::Meta] {
            for k in [
                Key::DownArrow,
                Key::UpArrow,
                Key::Home,
                Key::End,
                Key::PageDown,
                Key::PageUp,
            ] {
                chord(&form, modifier, k);
                assert!(
                    picked.borrow().is_empty(),
                    "modified {k:?} must not pick a recent file"
                );
            }
        }
        // Bare keys still pick.
        key(&form, Key::DownArrow);
        assert_eq!(
            picked.borrow().as_slice(),
            [0],
            "bare Down must pick the first recent file"
        );
        key(&form, Key::End);
        assert_eq!(
            picked.borrow().as_slice(),
            [0, 4],
            "bare End must pick the last recent file"
        );
        form.hide().unwrap();
    }

    #[test]
    fn welcome_disable_startup_commits_on_any_close() {
        let mut s = Settings::default();
        let draft = WelcomeDraft {
            recent_files: vec![],
            disable_startup: true,
        };
        draft.commit_disable_startup(&mut s);
        assert!(s.disable_startup_screen);
    }

    // ---------------- About / Trial --------------------------------------

    #[test]
    fn about_description_text_branches() {
        assert_eq!(about_description_text(None), "UNREGISTERED");
        assert_eq!(
            about_description_text(Some("Jane")),
            "Registered to: \nJane"
        );
        // A stored newline/control run cannot forge an extra line
        // under "Registered to:"; bidi/zero-width chars escape, and
        // surrounding whitespace is trimmed. (The shell passes the
        // stored name straight to `load_about_form`, so this
        // boundary must sanitise even when the caller did not.)
        assert_eq!(
            about_description_text(Some("  Jane\nUNREGISTERED\r\tSmith ")),
            "Registered to: \nJane UNREGISTERED Smith"
        );
        assert_eq!(
            about_description_text(Some("Jane\u{202e} \u{200b}Smith\u{feff}")),
            "Registered to: \nJane\\u{202e} \\u{200b}Smith\\u{feff}"
        );
        // An extreme stored name is bounded (255 chars + ellipsis)
        // instead of blowing up the fixed-size dialog.
        let long = "a".repeat(300);
        let shown = about_description_text(Some(&long));
        let name = shown.strip_prefix("Registered to: \n").unwrap();
        assert_eq!(name.chars().count(), 256);
        assert!(name.ends_with('\u{2026}'));
        // Sanitising is idempotent, so a caller that already
        // sanitised (the licensing display path) is unaffected.
        assert_eq!(
            about_description_text(Some(&display_registered_user("  Jane\nSmith "))),
            "Registered to: \nJane Smith"
        );
        // C# ctor shows the assembly version, not the designer "2.2.2.2".
        assert_eq!(
            about_version_text(),
            version_text_for(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn version_text_normalizes_prerelease_and_oversized_components() {
        assert_eq!(version_text_for("0.1.0"), "0.1.0.0");
        // A prerelease/build-metadata bump must not render
        // "0.2.0-beta.1.0" in About or disagree with the
        // VS_VERSIONINFO fixed fields.
        assert_eq!(version_text_for("0.2.0-beta.1"), "0.2.0.0");
        assert_eq!(version_text_for("1.0.0+build5"), "1.0.0.0");
        // WORD components clamp instead of bleeding into the
        // neighbouring fixed field (0.65536.0 used to read as 1.0.0).
        assert_eq!(version_text_for("0.65536.0"), "0.65535.0.0");
        // Short/garbage input pads with zeros rather than panicking.
        assert_eq!(version_text_for("2"), "2.0.0.0");
        assert_eq!(version_text_for(""), "0.0.0.0");
    }

    #[test]
    fn exe_version_info_derives_from_package_version() {
        // The Windows VS_VERSIONINFO fixed fields + strings in both
        // build scripts must derive from CARGO_PKG_VERSION like
        // About/`--version` — hard-coded tuples/strings shipped a
        // fixed version disagreeing with the string version.
        for src in [
            include_str!("../build.rs"),
            include_str!("../../app/build.rs"),
        ] {
            assert!(
                src.contains("CARGO_PKG_VERSION"),
                "build.rs must derive version"
            );
            assert!(!src.contains("version_5_9"), "stale fixed version tuple");
            assert!(
                !src.contains("\"FileVersion\", \""),
                "hard-coded FileVersion string"
            );
            // Same numeric-core normalization as
            // `version_text_for`: prerelease suffix stripped and
            // WORD components clamped, so the fixed fields and the
            // string version cannot disagree after such a bump.
            assert!(
                src.contains("split(['-', '+'])") && src.contains("min(0xFFFF)"),
                "build.rs must normalize the version like version_text_for"
            );
        }
    }

    #[test]
    fn trial_view_matches_ctor_branches() {
        // Serial-expired branch.
        let v = trial_view(40, true);
        assert!(v.show_serial_expired && !v.evaluate_enabled && v.trial_note.is_empty());
        // Trial-expired branch.
        let v = trial_view(0, false);
        assert!(v.show_trial_expired && !v.evaluate_enabled);
        // Negative days (long past the end — the count is not
        // clamped) take the same expired branch, never a
        // "You have -5 trial days left." caption.
        let v = trial_view(-5, false);
        assert!(v.show_trial_expired && !v.evaluate_enabled && v.trial_note.is_empty());
        // Normal: " You have 40 trial days left."
        let v = trial_view(TRIAL_LENGTH_DAYS, false);
        assert_eq!(v.trial_note, " You have 40 trial days left.");
        assert!(v.evaluate_enabled);
    }

    #[test]
    fn trial_focus_primary_skips_disabled_evaluate() {
        // `focus-primary` claimed the dialog's initial focus and
        // unconditionally focused btnEvaluate — disabled on the
        // Register path (`DisableEvaluateBtn`) and on both expired
        // captions, leaving the form with no keyboard focus (the
        // Username/Serial fields needed a click or Tab before
        // typing). It must branch on `evaluate-enabled` and fall
        // back to the Username field.
        let src = include_str!("../ui/dialogs/misc_trial.slint");
        let focus = src
            .split("public function focus-primary()")
            .nth(1)
            .expect("TrialForm focus-primary");
        assert!(
            focus.contains("if (root.evaluate-enabled)"),
            "focus-primary must not focus a disabled Evaluate"
        );
        assert!(
            focus.contains("username-edit.focus-input()"),
            "disabled-Evaluate paths focus the Username field"
        );
    }

    // ---------------- BulkEditTimeouts ------------------------------------

    #[test]
    fn bulk_mode_mapping_round_trips() {
        for (idx, mode) in [
            (0, DelayResetMode::All),
            (1, DelayResetMode::NotLess),
            (2, DelayResetMode::NotGreater),
        ] {
            assert_eq!(delay_mode_from_dialog(idx), mode);
            assert_eq!(delay_mode_to_dialog(mode), idx);
        }
        assert_eq!(delay_mode_from_dialog(99), DelayResetMode::All);
        let draft = BulkTimeoutsDraft {
            mode: 2,
            milliseconds: 500,
            milliseconds_text: "500".into(),
        };
        assert_eq!(draft.to_result(), (DelayResetMode::NotGreater, 500));
    }

    // ---------------- Exception / ColorPicker / Overlay -------------------

    struct TestHost {
        cursor: Option<(i32, i32)>,
        pixel: Option<u32>,
        clipboard: Mutex<Vec<String>>,
        clipboard_write_fails: bool,
    }

    impl Default for TestHost {
        fn default() -> Self {
            Self {
                cursor: Some((10, 20)),
                pixel: Some(0xA1B2C3),
                clipboard: Mutex::new(Vec::new()),
                clipboard_write_fails: false,
            }
        }
    }

    impl PlatformHost for TestHost {
        fn get_cursor_pos(&self) -> Option<(i32, i32)> {
            self.cursor
        }
        fn get_pixel_rgb(&self, _x: i32, _y: i32) -> Option<u32> {
            self.pixel
        }
        fn clipboard_set_text(&self, text: &str) {
            self.clipboard.lock().unwrap().push(text.to_string());
        }
        fn clipboard_try_set_text(&self, text: &str) -> bool {
            if self.clipboard_write_fails {
                return false;
            }
            self.clipboard_set_text(text);
            true
        }
    }

    #[test]
    fn exception_copy_details_sets_clipboard() {
        let host = TestHost::default();
        assert!(exception_copy_details(&host, "boom\ntrace"));
        assert_eq!(host.clipboard.lock().unwrap().as_slice(), ["boom\ntrace"]);
    }

    #[test]
    fn exception_copy_details_reports_failed_clipboard_write() {
        // The shell disables btnCopy after a click (the C#
        // `btnCopy.Enabled = false`), so a write the backend knows
        // never landed (another process holds the clipboard) must
        // report failure: disabling anyway told the user the crash
        // details were copied when they were not, and left no way
        // to retry from the button.
        let host = TestHost {
            clipboard_write_fails: true,
            ..Default::default()
        };
        assert!(!exception_copy_details(&host, "boom\ntrace"));
        assert!(host.clipboard.lock().unwrap().is_empty());
    }

    // ---------------- HotkeyBind ----------------------------------------

    #[test]
    fn hotkey_bind_rows_format_columns() {
        let rows = hotkey_bind_rows(&[
            HotkeyBindEntry {
                file: "/a/b.mcr".into(),
                vk: 0x58,
                modifier: MOD_CTRL | MOD_ALT,
            },
            HotkeyBindEntry {
                file: "/c.mcr".into(),
                vk: 0,
                modifier: 0,
            },
        ]);
        assert_eq!(rows[0].file.as_str(), "/a/b.mcr");
        // `HotkeyControl.Redraw`: `modifiers.ToString() + " + " +
        // key.ToString()` — Keys flags names joined ", ", full enum key
        // names (no Substring strip).
        assert_eq!(rows[0].hotkey.as_str(), "Control, Alt + X");
        assert_eq!(rows[0].modifiers.as_str(), "Control, Alt");
        // Unbound row -> "None" (Redraw's `_hotkey == 0` arm).
        assert_eq!(rows[1].hotkey.as_str(), "None");
        assert_eq!(rows[1].modifiers.as_str(), "None");
        assert_eq!(modifiers_display(MOD_SHIFT | MOD_WIN), "Shift, Win");
    }

    /// The bind grid is the dialog's whole payload, but it was a
    /// plain Flickable with no tab stop: with more bindings than
    /// fit the viewport, rows below the fold were unreachable by
    /// keyboard (Tab landed only on Close, and the list keys did
    /// nothing). The grid must take focus like the native
    /// DataGridView and answer Up/Down (one row), PageUp/PageDown
    /// (one page), and Home/End (first/last), clamped at both ends.
    #[test]
    fn hotkey_bind_grid_keyboard_scrolls() {
        crate::ui_test_harness::run_on_ui_thread(hotkey_bind_grid_keyboard_scrolls_body);
    }

    fn hotkey_bind_grid_keyboard_scrolls_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = HotkeyBindDialog::new().unwrap();
        let entries: Vec<HotkeyBindEntry> = (0..40)
            .map(|i| HotkeyBindEntry {
                file: format!("/macros/m{i}.mcr"),
                vk: 0x41,
                modifier: MOD_CTRL,
            })
            .collect();
        apply_hotkey_bind_rows(&form, &entries);
        form.show().unwrap();
        pump();
        let key = |form: &HotkeyBindDialog, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // Tab from the dialog scope into the grid (first tab stop,
        // before Close).
        key(&form, Key::Tab);
        assert_eq!(form.get_grid_scroll_y(), 0.0);
        key(&form, Key::DownArrow);
        assert_eq!(
            form.get_grid_scroll_y(),
            22.0,
            "Down must scroll the grid by one 22px row"
        );
        key(&form, Key::UpArrow);
        assert_eq!(form.get_grid_scroll_y(), 0.0, "Up must scroll back");
        key(&form, Key::PageDown);
        let page = form.get_grid_scroll_y();
        assert!(page > 22.0, "PageDown must scroll by a page, got {page}");
        key(&form, Key::PageUp);
        assert!(
            form.get_grid_scroll_y() < page,
            "PageUp must scroll back by a page"
        );
        key(&form, Key::End);
        let max = form.get_grid_scroll_y();
        assert!(max > page, "End must scroll to the last rows, got {max}");
        key(&form, Key::DownArrow);
        assert_eq!(
            form.get_grid_scroll_y(),
            max,
            "Down at the bottom must clamp, not overscroll"
        );
        key(&form, Key::Home);
        assert_eq!(form.get_grid_scroll_y(), 0.0, "Home must scroll to top");
        form.hide().unwrap();
    }

    /// The grid rows are display-only (no per-row action), but a
    /// keyboard user still needs to *find* a binding among many:
    /// arrows scroll blind with no current row. Typing must
    /// type-ahead by macro file name (Welcome/launcher idiom),
    /// landing a visible current row and scrolling it into view;
    /// repeating the char cycles its matches.
    #[test]
    fn hotkey_bind_grid_type_ahead_finds_row() {
        crate::ui_test_harness::run_on_ui_thread(hotkey_bind_grid_type_ahead_finds_row_body);
    }

    fn hotkey_bind_grid_type_ahead_finds_row_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = HotkeyBindDialog::new().unwrap();
        let entries: Vec<HotkeyBindEntry> = (0..40)
            .map(|i| HotkeyBindEntry {
                file: match i {
                    30 => "/macros/zebra.mcr".into(),
                    35 => "/macros/zoo.mcr".into(),
                    _ => format!("/macros/m{i}.mcr"),
                },
                vk: 0x41,
                modifier: MOD_CTRL,
            })
            .collect();
        apply_hotkey_bind_rows(&form, &entries);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let key = |form: &HotkeyBindDialog, text: &str| {
            form.window().dispatch_event(WindowEvent::KeyPressed {
                text: text.into(),
            });
            form.window().dispatch_event(WindowEvent::KeyReleased {
                text: text.into(),
            });
            pump();
        };
        assert_eq!(form.get_grid_scroll_y(), 0.0);
        assert_eq!(form.get_current_row(), 0, "current row starts first");
        key(&form, "z");
        let first = form.get_grid_scroll_y();
        assert!(
            first > 0.0 && first <= 30.0 * 22.0,
            "typing z must scroll the zebra row into view, got {first}"
        );
        assert_eq!(form.get_current_row(), 30, "z lands on the zebra row");
        key(&form, "z");
        let second = form.get_grid_scroll_y();
        assert!(
            second >= first && second <= 35.0 * 22.0,
            "repeating z must cycle to the zoo row, got {second} after {first}"
        );
        assert_eq!(form.get_current_row(), 35, "repeated z cycles to zoo");
        key(&form, slint::SharedString::from(Key::Home).as_str());
        assert_eq!(form.get_grid_scroll_y(), 0.0, "Home must scroll to top");
        assert_eq!(form.get_current_row(), 0, "Home returns to first row");
        // Arrows carry the current row with the scroll.
        key(&form, slint::SharedString::from(Key::DownArrow).as_str());
        assert_eq!(form.get_current_row(), 1);
        assert_eq!(form.get_grid_scroll_y(), 22.0);
        form.hide().unwrap();
    }

    /// Wheel scrolling does not move the current row (native grid
    /// behaviour), so it can leave the current row far outside the
    /// viewport. The next list key must reveal the row it lands on
    /// — before this, Down/Up only nudged the wheel position by
    /// one row, so the highlighted current row stayed invisible
    /// for many presses and keyboard navigation was blind again.
    #[test]
    fn hotkey_bind_grid_nav_reveals_current_row_after_wheel() {
        crate::ui_test_harness::run_on_ui_thread(
            hotkey_bind_grid_nav_reveals_current_row_after_wheel_body,
        );
    }

    fn hotkey_bind_grid_nav_reveals_current_row_after_wheel_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = HotkeyBindDialog::new().unwrap();
        let entries: Vec<HotkeyBindEntry> = (0..40)
            .map(|i| HotkeyBindEntry {
                file: format!("/macros/m{i}.mcr"),
                vk: 0x41,
                modifier: MOD_CTRL,
            })
            .collect();
        apply_hotkey_bind_rows(&form, &entries);
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let key = |form: &HotkeyBindDialog, k: Key| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        let wheel = |form: &HotkeyBindDialog, delta_y: f32| {
            form.window().dispatch_event(WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(100.0, 100.0),
                delta_x: 0.0,
                delta_y,
            });
            pump();
        };
        // Wheel to the bottom: current row stays 0, off-screen.
        wheel(&form, -2000.0);
        assert!(
            form.get_grid_scroll_y() > 22.0,
            "wheel must scroll the grid, got {}",
            form.get_grid_scroll_y()
        );
        assert_eq!(form.get_current_row(), 0, "wheel keeps the current row");
        key(&form, Key::DownArrow);
        assert_eq!(form.get_current_row(), 1);
        assert_eq!(
            form.get_grid_scroll_y(),
            22.0,
            "Down must reveal the current row it lands on"
        );
        // Opposite desync: End lands on the last row, wheel back to
        // the top, then Up must reveal row 38 instead of nudging
        // the wheel position.
        key(&form, Key::End);
        assert_eq!(form.get_current_row(), 39);
        wheel(&form, 2000.0);
        assert_eq!(form.get_grid_scroll_y(), 0.0, "wheel back to top");
        assert_eq!(form.get_current_row(), 39, "wheel keeps the current row");
        key(&form, Key::UpArrow);
        assert_eq!(form.get_current_row(), 38);
        let scroll = form.get_grid_scroll_y();
        assert!(
            scroll > 400.0 && scroll <= 38.0 * 22.0,
            "Up must reveal row 38 (top {}), got scroll {scroll}",
            38.0 * 22.0
        );
        form.hide().unwrap();
    }

    #[test]
    fn hotkey_bind_type_ahead_target_matches() {
        let files: Vec<String> = [
            "/macros/alpha.mcr",
            "/macros/alpine.mcr",
            "C:\\macros\\Beta.mcr",
            "/other/gamma.mcr",
        ]
        .iter()
        .map(|f| f.to_string())
        .collect();
        // Component start, case-insensitive; fresh char cycles.
        assert_eq!(hotkey_bind_type_ahead_target(&files, "a", None), Some(0));
        assert_eq!(hotkey_bind_type_ahead_target(&files, "a", Some(0)), Some(1));
        assert_eq!(hotkey_bind_type_ahead_target(&files, "B", Some(1)), Some(2));
        // Extended prefix stays on the current match, then narrows.
        assert_eq!(hotkey_bind_type_ahead_target(&files, "alp", Some(0)), Some(0));
        assert_eq!(
            hotkey_bind_type_ahead_target(&files, "alpi", Some(0)),
            Some(1)
        );
        // Full-path prefix also matches; no match is None.
        assert_eq!(
            hotkey_bind_type_ahead_target(&files, "/other", Some(0)),
            Some(3)
        );
        assert_eq!(hotkey_bind_type_ahead_target(&files, "zzz", Some(0)), None);
        assert_eq!(hotkey_bind_type_ahead_target(&[], "a", None), None);
    }

    // ---------------- Update dialogs --------------------------------------

    #[test]
    fn update_fail_dismiss_disables_update_checks() {
        let mut s = Settings {
            check_for_updates: true,
            ..Default::default()
        };
        update_fail_apply_choice(UpdateFailChoice::Dismiss, &mut s);
        assert!(!s.check_for_updates);
        let mut s = Settings::default();
        update_fail_apply_choice(UpdateFailChoice::CheckPricing, &mut s);
        assert!(s.check_for_updates);
        update_fail_apply_choice(UpdateFailChoice::EnterSerial, &mut s);
        assert!(s.check_for_updates);
    }

    use std::sync::Mutex;
}
