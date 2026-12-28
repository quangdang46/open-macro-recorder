//! Recording core — shared semantics implemented from the specification,
//! the specification and the duplicated state machines inside
//! `WinInputHook` and `MacInputRecorder`.
//! Platform hooks/taps land in the `plat-macos-input` bead; they drive
//! [`Recorder`] through the `on_*` event methods below.
//!
//! Faithful quirks kept from the specified:
//! - `AddDelay` inserts a `DELAY` command before each recorded event only
//!   when the monotonic-clock delta is **> 1 ms** (a gap longer than one
//!   `DELAY` field can hold is split across consecutive `DELAY` commands
//!   so the recorded total is preserved), and does NOT fire
//!   `CommandsChanged` (only real commands do).
//! - The first `KeyUp` after start/resume is skipped when the command list
//!   is empty or `just_resumed` is set (the hotkey that started recording
//!   must not be captured) — except the release of a key whose `KeyDown`
//!   was recorded before the pause and is still held, which must pair
//!   with that `KeyDown` instead of leaving the key down at playback.
//!   Mouse button releases get the same treatment: a release with no
//!   recorded press is dropped at start/after resume, while a button
//!   held through the pause still records its release.
//! - `Stop` trims trailing `DELAY` commands (`RemoveLastDelays`).
//! - `RecordingMouse.Create` precedence: mouse-offsets delta ('C' mode) →
//!   foreground-window-relative ('R' mode, only inside the fg rect and only
//!   when the fg window is not desktop/taskbar/self) → absolute.
//! - Left/right button codes are swapped when the OS reports swapped buttons
//!   or `Settings.InvertMouseButtons` is on.
//! - A drag keeps the coordinate frame chosen at its recorded press
//!   for its moves, wheel ticks and release: crossing the foreground
//!   rect boundary mid-drag (or toggling the coordinate settings)
//!   must not switch frames, or the drop point lands in a different
//!   frame from the grab point at playback. The frame resets when
//!   the last held button releases. Relative coordinates still
//!   subtract the foreground origin at each event, matching
//!   playback, which adds the then-current origin back — a window
//!   moving with the cursor mid-drag records a steady relative
//!   point instead of a jump.
//! - A holder released during a pause leaves no orphan: a
//!   re-press of a button whose recorded press is still
//!   unmatched synthesizes the missing release first, and a
//!   split-chord modifier down is dropped at resume so its
//!   stale mark cannot eat the next genuine tap. Any other key
//!   held across the pause — modifier with a recorded partner
//!   included — gets the same pairing on its first press after
//!   resume: that press cannot be told apart from auto-repeat
//!   of a key held through the pause, so the held-through case
//!   normalizes to release plus immediate re-press, preserving
//!   the recorded down (repeat) count. A holder — key or mouse
//!   button — never re-pressed pairs at `stop` instead of
//!   ending the macro as an orphan down.
//! - Toggling a recording filter mid-chord keeps the chord whole:
//!   a recorded modifier whose partner press was filtered out is
//!   removed with its release instead of remaining as a bare tap,
//!   and a recorded partner whose modifier press was filtered out
//!   gains the modifier down (its release then pairs normally).
//!   The partner may itself be a modifier (a modifier-only chord),
//!   and Win/Command (VK 91/92) and the generic Shift/Ctrl/Alt
//!   (VK 16/17/18, which injected input can feed the Windows hook
//!   verbatim) count as chord modifiers.
//! - `flagsChanged` modifier inference stays platform-side: backends map
//!   modifier events to plain VK `KeyDown`/`KeyUp` before calling
//!   [`Recorder::on_key_event`]. `KeyPress` is never recorded.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::command::{MacroCommand, SharedCommand};
use crate::commands::input::{DelayCommand, KeyboardCommand, MouseCommand};
use crate::host::PlatformHost;
use crate::primitives::{
    canonical_hotkey_vk, is_armable_hotkey_vk, CoordinatesMode, HotkeyModifiers, KeyboardEventType,
    MouseEventCodes,
};
use crate::settings::Settings;

/// Windows `WHEEL_DELTA` — one wheel notch. Other platforms pass their own
/// `units_per_notch` to [`Recorder::on_mouse_wheel`].
pub const WINDOWS_WHEEL_DELTA: i32 = 120;

/// Scroll lines per wheel notch on macOS — the recorded
/// `WheelDelta` is in notches and playback injects 3 lines per
/// notch, so a recorded delta of 3 lines is one notch. See
/// [`Recorder::on_macos_scroll`] for how sub-notch remainders
/// carry between events.
pub const MACOS_SCROLL_UNITS_PER_NOTCH: i32 = 3;

fn shared(cmd: impl MacroCommand + 'static) -> SharedCommand {
    Arc::new(Mutex::new(cmd))
}

// ---------- RecordingMouse ----------

/// Port of `RecordingMouse` — coordinate-mode selection plus L/R button
/// swap for every recorded mouse event (moves, buttons and wheel all record
/// coordinates).
#[derive(Debug, Default)]
pub struct RecordingMouse {
    last_x: Option<i32>,
    last_y: Option<i32>,
}

/// Coordinate frame pinned for one drag gesture (see the module
/// docs). `fallback_origin` is the last foreground rect origin
/// seen while relative: if the foreground window turns special
/// or its rect query fails mid-drag, later events keep
/// subtracting that origin instead of falling back to absolute
/// coordinates in the middle of the gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DragFrame {
    mode: CoordinatesMode,
    fallback_origin: Option<(i32, i32)>,
}

impl RecordingMouse {
    pub fn new() -> Self {
        Self::default()
    }

    /// Specified `RecordingMouse.Clear` — forgets the last point so the next
    /// `create` in offsets mode falls through to the relative/absolute path.
    pub fn clear(&mut self) {
        self.last_x = None;
        self.last_y = None;
    }

    /// Port of `RecordingMouse.Create`. `wheel_delta` is already normalized
    /// to WHEEL_DELTA units by the caller (see [`wheel_delta_units`]); pass
    /// 0 for non-wheel events.
    ///
    /// Coordinate precedence, verbatim from the specified:
    /// 1. `Settings.RecordMouseOffsets` AND a previous point exists →
    ///    `RelativeToCurrentMousePosition` ('C') with x/y as deltas.
    /// 2. else `Settings.RecordRelativeMouseCoords` → `RelativeToForegroundWnd`
    ///    ('R') when the point is inside the foreground window rect AND the
    ///    foreground window is not special (desktop/taskbar/this app);
    ///    otherwise `Absolute`.
    /// 3. else `Absolute`.
    ///
    /// L/R down/up codes swap when `host.mouse_buttons_swapped()` or
    /// `settings.invert_mouse_buttons`. The last point is always updated.
    pub fn create(
        &mut self,
        x: i32,
        y: i32,
        code: MouseEventCodes,
        wheel_delta: i32,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) -> MouseCommand {
        self.create_in_frame(x, y, code, wheel_delta, host, settings, None)
            .0
    }

    /// [`RecordingMouse::create`] inside a pinned drag frame.
    /// `frame` is the frame chosen at the drag's recorded press;
    /// `None` chooses per the usual precedence. Returns the
    /// command plus the frame actually used, so the caller can
    /// pin it at a press and refresh the relative fallback
    /// origin as the foreground window moves. A pinned relative
    /// frame subtracts the current foreground origin whether or
    /// not the point is still inside the rect; a pinned absolute
    /// frame stays absolute inside it; a pinned offsets frame
    /// keeps delta-ing from the last recorded point. Settings
    /// toggled mid-drag do not switch the frame.
    pub(crate) fn create_in_frame(
        &mut self,
        x: i32,
        y: i32,
        code: MouseEventCodes,
        wheel_delta: i32,
        host: &dyn PlatformHost,
        settings: &Settings,
        frame: Option<DragFrame>,
    ) -> (MouseCommand, DragFrame) {
        let mut cmd = MouseCommand::default();
        let mut fallback_origin = frame.and_then(|f| f.fallback_origin);
        let pinned = frame.map(|f| f.mode);
        if pinned == Some(CoordinatesMode::Absolute) {
            cmd.mouse_x = x;
            cmd.mouse_y = y;
            cmd.coordinates_mode = CoordinatesMode::Absolute;
        } else if pinned == Some(CoordinatesMode::RelativeToForegroundWnd) {
            let fg = if host.is_foreground_window_special() {
                None
            } else {
                host.get_foreground_window_rect()
            };
            match fg {
                Some(rect) => {
                    fallback_origin = Some((rect.left, rect.top));
                    cmd.mouse_x = x.saturating_sub(rect.left);
                    cmd.mouse_y = y.saturating_sub(rect.top);
                    cmd.coordinates_mode = CoordinatesMode::RelativeToForegroundWnd;
                }
                None => match fallback_origin {
                    Some((left, top)) => {
                        cmd.mouse_x = x.saturating_sub(left);
                        cmd.mouse_y = y.saturating_sub(top);
                        cmd.coordinates_mode = CoordinatesMode::RelativeToForegroundWnd;
                    }
                    None => {
                        cmd.mouse_x = x;
                        cmd.mouse_y = y;
                        cmd.coordinates_mode = CoordinatesMode::Absolute;
                    }
                },
            }
        } else if (pinned == Some(CoordinatesMode::RelativeToCurrentMousePosition)
            || settings.record_mouse_offsets)
            && self.last_x.is_some()
            && self.last_y.is_some()
        {
            // last_x/last_y are set/cleared together; unwrap is safe.
            // Saturating: extreme coordinates from a misbehaving
            // backend must not overflow-panic / wrap to the opposite
            // screen edge.
            cmd.mouse_x = x.saturating_sub(self.last_x.unwrap_or(x));
            cmd.mouse_y = y.saturating_sub(self.last_y.unwrap_or(y));
            cmd.coordinates_mode = CoordinatesMode::RelativeToCurrentMousePosition;
        } else if settings.record_relative_mouse_coords {
            let fg = if host.is_foreground_window_special() {
                None
            } else {
                host.get_foreground_window_rect()
            };
            match fg {
                Some(rect) if rect.contains(x, y) => {
                    fallback_origin = Some((rect.left, rect.top));
                    cmd.mouse_x = x.saturating_sub(rect.left);
                    cmd.mouse_y = y.saturating_sub(rect.top);
                    cmd.coordinates_mode = CoordinatesMode::RelativeToForegroundWnd;
                }
                _ => {
                    cmd.mouse_x = x;
                    cmd.mouse_y = y;
                    cmd.coordinates_mode = CoordinatesMode::Absolute;
                }
            }
        } else {
            cmd.mouse_x = x;
            cmd.mouse_y = y;
            cmd.coordinates_mode = CoordinatesMode::Absolute;
        }

        let code = if host.mouse_buttons_swapped() || settings.invert_mouse_buttons {
            swap_mouse_buttons(code)
        } else {
            code
        };

        cmd.mouse_event_code = code;
        cmd.wheel_delta = wheel_delta;
        self.last_x = Some(x);
        self.last_y = Some(y);
        let used = DragFrame {
            mode: cmd.coordinates_mode,
            fallback_origin: if cmd.coordinates_mode == CoordinatesMode::RelativeToForegroundWnd {
                fallback_origin
            } else {
                None
            },
        };
        (cmd, used)
    }
}

/// L/R down/up swap applied by `RecordingMouse.Create` — middle button,
/// move and wheel codes pass through unchanged.
fn swap_mouse_buttons(code: MouseEventCodes) -> MouseEventCodes {
    match code {
        MouseEventCodes::LeftButtonDown => MouseEventCodes::RightButtonDown,
        MouseEventCodes::RightButtonDown => MouseEventCodes::LeftButtonDown,
        MouseEventCodes::LeftButtonUp => MouseEventCodes::RightButtonUp,
        MouseEventCodes::RightButtonUp => MouseEventCodes::LeftButtonUp,
        _ => code,
    }
}

/// Normalize a raw platform wheel delta to WHEEL_DELTA units — the specified
/// `(short)mouseData / WHEEL_DELTA` integer division (truncates toward zero,
/// same as Rust `/`). `units_per_notch` is platform-specific: 120 on Windows,
/// a different scale on macOS (see `MacInputRecorder.RecordScroll`).
pub fn wheel_delta_units(raw_delta: i32, units_per_notch: i32) -> i32 {
    // A degenerate scale from a platform backend (0, or -1 against
    // i32::MIN) must not panic the recording thread mid-session.
    raw_delta.checked_div(units_per_notch).unwrap_or_else(|| {
        if units_per_notch == 0 {
            0
        } else {
            i32::MAX
        }
    })
}

/// Windows `MSLLHOOKSTRUCT.mouseData` → the value the reference
/// `SystemHook.MouseCallback` feeds its `wheelDelta` chain
///: `(int)mouseData / 65536` — a signed division of the
/// WHOLE DWORD, so the low word (MK_* modifier flags) stays in and the
/// division truncates toward zero. Feed the result as
/// `WheelScroll::raw_delta` with `units_per_notch = WINDOWS_WHEEL_DELTA`;
/// [`wheel_delta_units`] then performs the second `/ 120` step, reproducing
/// `(int)mouseData / 65536 / 120` exactly. Do NOT substitute the cross-platform design's
/// clean high word `(mouse_data >> 16) as u16 as i16` — for a negative
/// delta with a nonzero low word the specified behaviour truncates one notch closer
/// to zero (e.g. delta -120 + MK_CONTROL records `WheelDelta = 0`).
pub fn windows_wheel_field_delta(mouse_data: u32) -> i32 {
    (mouse_data as i32) / 65_536
}

// ---------- RecordingTrimmer ----------

/// Sided modifier VK range (VK_LSHIFT..VK_RMENU = 0xA0..0xA5).
/// The generic Shift/Ctrl/Alt (VK 16/17/18) and Win/Command
/// (VK 91/92) are modifiers too — see `Recorder::is_modifier_vk`.
const MODIFIER_VK_MIN: i32 = 160;
const MODIFIER_VK_MAX: i32 = 165;

fn keyboard_info(cmd: &SharedCommand) -> Option<(i32, KeyboardEventType)> {
    cmd.lock()
        .unwrap_or_else(|e| e.into_inner())
        .keyboard_key_info()
}

fn is_mouse_click_code(code: MouseEventCodes, swapped: bool) -> bool {
    match code {
        MouseEventCodes::LeftButtonDown | MouseEventCodes::LeftButtonUp => !swapped,
        MouseEventCodes::RightButtonDown | MouseEventCodes::RightButtonUp => swapped,
        // The primary button's double-click press form is stored
        // verbatim under either swap (only its release is
        // re-sided), so it qualifies either way; leaving it
        // behind would keep the strip press and let the scan
        // eat a genuine release ahead of it instead.
        MouseEventCodes::Other(515) => true,
        _ => false,
    }
}

/// Drops the hotkey's own key event when pausing/aborting. Scans
/// the last ~10 commands, removes modifier key events and
/// the FIRST non-modifier keyboard event found. Modifiers are
/// the sided VK 160-165 plus generic Shift/Ctrl/Alt (VK 16/17/18)
/// and Win/Command (VK 91/92): injected input can feed a
/// synthetic generic trigger chord to the hook verbatim, and
/// treating its modifier as the first non-modifier (or leaving
/// it behind once the trigger key consumed that slot) would
/// orphan the modifier down. Returns whether a key event was
/// removed.
///
/// The scan reaches index 0 on a short list: pausing before
/// anything genuine was recorded leaves
/// only the trigger chord (a bare trigger, modifier + trigger,
/// or the chord split by its delay), and leaving it in place
/// would let pause-held pairing synthesize its releases into a
/// recorded tap. Callers only trim on the pause/stop hotkey
/// path with the gate pinned at the trigger press, so the tail
/// non-modifier is the trigger, never a genuine key; a modifier
/// at index 0 is the one ambiguous case — it also starts a
/// genuine chord — so it is removed only when no genuine
/// content (a kept key, click, wheel, or other command; delays
/// and bare mouse moves do not count) would lose its modifier.
///
/// The chord's modifier can also fall outside the window when
/// delay/move rows land between its press and the trigger
/// press (holding the modifier while the mouse moves): once
/// the trigger is removed, a still-unmatched modifier down
/// with no genuine partner after it (a kept key press, click,
/// or wheel event; delays and bare moves do not count) is
/// the chord's and goes too, wherever it sits — leaving it
/// would let pause-held pairing synthesize its release at
/// `stop` and chord genuine commands recorded after resume.
/// A modifier genuinely chorded with kept content survives.
/// If nothing but delays remains, they timed only the
/// trigger and are dropped as well, so a stop records no
/// lone delay and a resume starts fresh.
///
/// The main key can likewise fall outside the window when
/// delay/move rows queued after its press (the mouse still
/// moving while the pause/stop is dispatched) drain ahead of
/// the trim, with a click or wheel tick among them: the scan
/// then continues past delay, mouse, and modifier rows to
/// the tail-most non-modifier key event, wherever it sits.
/// A non-input command shields whatever key event sits ahead
/// of it — the scan stops there rather than eat a key event
/// it cannot attribute to the trigger. When the removed
/// event is the trigger's release (a tap that drained whole
/// before the gate closed) its matching press goes too, and
/// auto-repeat presses of a held trigger go with the last
/// one; a completed genuine tap of the same key ahead of
/// the trigger, separated from it by the chord modifier or
/// its own release, survives.
///
/// A modifier-only trigger (the chord's main key is itself
/// a modifier, or there is none) has no main key to find:
/// when its press or its whole tap is buried behind the
/// delay/move rows, the modifier segment at the tail goes
/// instead — an unmatched press with no genuine partner
/// after it, or a balanced tap with no genuine partner
/// content in it — wherever it sits past delay, mouse, and
/// modifier rows. A non-input command shields a modifier
/// segment ahead of it, as it shields a main key, and a
/// modifier genuinely chorded with a kept click, wheel
/// tick, or key press survives.
///
/// Residual, indistinguishable from the command list alone:
/// a genuine key event queued after the trigger press
/// drains into the tail-most key slot this trim attributes
/// to the trigger, and a genuine key ahead of a
/// modifier-only trigger is read as that trigger's main
/// key. Both histories produce the identical list and gate
/// as their mirror images (genuine chord ahead of a bare
/// trigger; bare trigger ahead of a genuine modifier), so
/// no list-only rule separates them. Callers that know
/// which chord fired use
/// [`remove_last_key_event_for_trigger`] instead, which
/// trims exactly that chord and leaves a genuine key
/// queued after it in place; this list-only form remains
/// for callers that do not know the trigger.
///
/// Gated on `Settings.EnableKeyboardRecording`.
pub fn remove_last_key_event(
    commands: &mut Vec<SharedCommand>,
    enable_keyboard_recording: bool,
) -> bool {
    if commands.is_empty() || !enable_keyboard_recording {
        return false;
    }
    let count = commands.len();
    let mut removed = false;
    let mut any_removed = false;
    // The removed main-key event and the index it sat at, so
    // its matching press segment can follow it out below.
    // Modifier removals ahead of that index shift it left.
    let mut removed_key: Option<(i32, KeyboardEventType)> = None;
    let mut removed_at: Option<usize> = None;
    // Last ~10 commands: `num + 10 > count` is the
    // underflow-free usize form of the window bound, and it
    // admits index 0 when the list is short enough that the
    // chord-only cases above fall inside the window.
    for num in (0..count).rev() {
        if num + 10 <= count {
            break;
        }
        if let Some((key_code, event)) = keyboard_info(&commands[num]) {
            if Recorder::is_modifier_vk(key_code) {
                if num == 0 && has_genuine_content(&commands[1..]) {
                    continue;
                }
                any_removed = true;
                commands.remove(num);
                if let Some(at) = removed_at.as_mut() {
                    if num < *at {
                        *at -= 1;
                    }
                }
            } else if !removed {
                removed = true;
                any_removed = true;
                removed_key = Some((key_code, event));
                removed_at = Some(num);
                commands.remove(num);
            }
        }
    }
    if !removed {
        // No main key in the window: it may sit further back
        // behind delay/move rows queued after its press (see
        // the doc comment).
        if let Some(index) = buried_trigger_key(commands) {
            removed = true;
            any_removed = true;
            removed_key = keyboard_info(&commands[index]);
            removed_at = Some(index);
            // Modifier rows after the main key queued with it
            // (the chord modifier's release, a post-trigger
            // modifier tap) are the trigger's too; the scan
            // already proved every row back there is delay,
            // mouse, or modifier. A modifier release among
            // them also takes its press ahead of the main key
            // when only delay/move/modifier rows separate the
            // two — a click, wheel tick, or kept key between
            // them makes that press a genuine chord instead.
            let mut tail_release_vks: Vec<i32> = Vec::new();
            for tail in (index + 1..commands.len()).rev() {
                if let Some((key_code, event)) = keyboard_info(&commands[tail]) {
                    if event == KeyboardEventType::KeyUp {
                        tail_release_vks.push(key_code);
                    }
                    commands.remove(tail);
                }
            }
            commands.remove(index);
            if !tail_release_vks.is_empty() {
                let mut doomed: Vec<usize> = Vec::new();
                let mut matched_vks: Vec<i32> = Vec::new();
                let mut scan = index;
                while scan > 0 {
                    scan -= 1;
                    if let Some((key_code, event)) = keyboard_info(&commands[scan]) {
                        if !Recorder::is_modifier_vk(key_code) {
                            break;
                        }
                        if event == KeyboardEventType::KeyUp {
                            // A release ahead of the main key
                            // pairs the press before it: that
                            // tap is genuine, not the chord's.
                            matched_vks.push(key_code);
                        } else if event == KeyboardEventType::KeyDown
                            && tail_release_vks.contains(&key_code)
                            && !matched_vks.contains(&key_code)
                        {
                            doomed.push(scan);
                        }
                        continue;
                    }
                    let cmd = commands[scan].lock().unwrap_or_else(|e| e.into_inner());
                    let delay_or_move = cmd.is_delay_command()
                        || cmd.mouse_event_code() == Some(MouseEventCodes::Move);
                    if !delay_or_move {
                        break;
                    }
                }
                if let Some(at) = removed_at.as_mut() {
                    *at -= doomed.len();
                }
                for scan in doomed.iter().rev() {
                    commands.remove(*scan);
                }
            }
        }
    }
    if !removed {
        // No main key anywhere reachable: a modifier-only
        // trigger's press or tap may still be buried behind
        // the delay/move rows (see the doc comment). The
        // window scan may already have taken part of that
        // segment; either way, delays left alone timed only
        // the trigger.
        any_removed |= remove_buried_modifier_only_trigger(commands);
        if any_removed {
            drop_delays_left_alone(commands);
        }
    }
    if removed {
        // A drained trigger tap or a held trigger's repeats
        // leave press rows behind the removed event; they go
        // too, or the chord survives as an orphan press.
        if let (Some((key_code, event)), Some(at)) = (removed_key, removed_at) {
            any_removed |= remove_trigger_press_segment(commands, key_code, event, at);
        }
        // The trigger is gone; its modifier may sit outside
        // the window behind delay/move rows, and its delays
        // may be all that is left (see the doc comment).
        any_removed |= remove_partnerless_modifier_downs(commands);
        drop_delays_left_alone(commands);
    }
    any_removed
}

/// The configured chord that fired a pause/stop trim: the
/// main key's VK plus its modifier mask, exactly as stored
/// in settings (`record_key`/`record_key_mod` for pause,
/// `abort_rec_key`/`abort_rec_key_mod` for stop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerChord {
    pub key: i32,
    pub modifiers: HotkeyModifiers,
}

/// How a recorded key press arrived, as observed in the
/// input feed itself rather than inferred from the command
/// list: `Fresh` is a press of a key the feed had seen
/// released (or never seen down), `Repeat` is a further
/// press with no release in between — auto-repeat of a
/// held key. The distinction survives rows the list drops
/// (a release skipped after resume, a filtered press): the
/// feed still saw them. A press whose origin the feed
/// cannot vouch for — the key was already down when the
/// gate last closed, or this is its first press since the
/// gate reopened (start/resume), so a press during the
/// closed gate and its auto-repeat may be what arrived —
/// carries no mark at all and keeps the list-only
/// behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressOrigin {
    Fresh,
    Repeat,
}

/// [`remove_last_key_event`] with the trigger chord's
/// identity known. A genuine key event queued after the
/// trigger press drains into the tail-most key slot, where
/// the list-only trim attributes it to the trigger and eats
/// it; with the identity, only the chord itself goes — its
/// main-key press segment (auto-repeats included, plus its
/// release when that drained too) and its partnerless
/// modifier downs — and genuine rows queued after it,
/// modifier taps of families outside the chord included,
/// stay. A modifier genuinely chorded with kept content
/// between its press and release also stays.
///
/// Candidate presses of the main key are ranked by how
/// exactly the modifier families held at the press match
/// the chord (exact, then a superset — subset-matching
/// backends fire with extra modifiers held — then a
/// non-empty subset, then a bare press as the tail-most key
/// event, whose modifier press predates the session), then
/// by still being unmatched (the trigger release is gated
/// by the pause/stop, a genuine tap queued after it is
/// balanced), then tail-most. `None`, or a chord whose main
/// key cannot arm, keeps the list-only behaviour; a known
/// chord with no matching press in the reachable tail
/// removes nothing rather than eat a genuine key in its
/// place. A non-input command shields whatever sits ahead
/// of it, as in the list-only scan.
///
/// Residuals the identity alone cannot separate: a
/// genuine re-press of the trigger key itself with only
/// delay/move/modifier rows between it and the trigger
/// press reads as auto-repeat, and a trigger tap that
/// drained whole ahead of a genuine tap of the same key
/// leaves two balanced taps, of which the tail-most is
/// taken. No list-only rule separates these: every such
/// list is identical to its auto-repeat mirror, at every
/// delay magnitude (the initial repeat delay is user
/// configuration), move shape (holding the chord while
/// moving the mouse), and modifier shape (repeat
/// continues across a modifier release or re-press). The
/// trim therefore errs toward removing the segment:
/// leaving a repeat behind would play the pause/stop
/// chord itself back, while eating a genuine re-press
/// loses one press made inside the dispatch race.
/// [`remove_last_key_event_for_trigger_with_origins`]
/// separates the two when the feed marked the presses.
pub fn remove_last_key_event_for_trigger(
    commands: &mut Vec<SharedCommand>,
    enable_keyboard_recording: bool,
    trigger: Option<TriggerChord>,
) -> bool {
    remove_last_key_event_for_trigger_with_origins(
        commands,
        enable_keyboard_recording,
        trigger,
        &[],
    )
}

/// [`remove_last_key_event_for_trigger`] with the
/// [`PressOrigin`] of recorded main-key presses known, by
/// command index. A `Repeat` press is auto-repeat of the
/// hold ahead of it and trims with that hold; a `Fresh`
/// press is a genuine re-press — the feed saw the release
/// between the two presses even when no release row
/// survives — and stays, as does everything of its own
/// hold. The trigger is then the earliest press of the
/// tail segment that matches the chord at least as exactly
/// as the ranked candidate: the first exact press is the
/// one that fired the hotkey, so a later fresh press
/// separated only by delay, mouse, and modifier rows is
/// the genuine re-press queued in the dispatch race, not
/// the trigger. A fresh press ahead of the candidate with
/// a worse chord match (a bare or subset genuine press
/// whose release row was dropped) is likewise a separate
/// hold and survives. Presses with no mark — origin
/// unknown — join the segment exactly as in the
/// identity-only trim, so an unmarked tail keeps the
/// legacy behaviour whole; in particular a repeat-marked
/// candidate still takes the fresh press its hold began
/// with, whose mirror (a subset trigger hold completed
/// mid-hold) must not leak.
///
/// Residuals no list-plus-origins rule separates: a fresh
/// re-press still holding the chord modifier, whose
/// release has not drained, keeps only its bare press —
/// identical to the mirror where the modifier released
/// unseen before a genuine bare re-press, and keeping the
/// modifier would chord that press and orphan the down;
/// and the earliest exact press is taken as the one that
/// fired, so a genuine exact press made while the hotkey
/// was disarmed mid-session trims ahead of the press that
/// later fired — identical to the fired-first mirror.
/// Separating either needs the caller to report the
/// modifier state or which press fired.
pub fn remove_last_key_event_for_trigger_with_origins(
    commands: &mut Vec<SharedCommand>,
    enable_keyboard_recording: bool,
    trigger: Option<TriggerChord>,
    origins: &[(usize, PressOrigin)],
) -> bool {
    let Some(trigger) = trigger.filter(|chord| is_armable_hotkey_vk(chord.key)) else {
        return remove_last_key_event(commands, enable_keyboard_recording);
    };
    if commands.is_empty() || !enable_keyboard_recording {
        return false;
    }
    // Reachable tail: past delay, mouse, and keyboard rows;
    // a non-input command shields whatever sits ahead of it.
    let mut region_start = 0;
    for (index, cmd) in commands.iter().enumerate().rev() {
        if keyboard_info(cmd).is_some() {
            continue;
        }
        let locked = cmd.lock().unwrap_or_else(|e| e.into_inner());
        if !locked.is_delay_command() && locked.mouse_event_code().is_none() {
            region_start = index + 1;
            break;
        }
    }
    let own_family = modifier_family(trigger.key);
    let expected: Vec<HotkeyModifiers> = [
        HotkeyModifiers::ALT,
        HotkeyModifiers::CONTROL,
        HotkeyModifiers::SHIFT,
        HotkeyModifiers::WIN,
    ]
    .into_iter()
    .filter(|flag| trigger.modifiers.canonical().contains(*flag))
    .filter(|flag| Some(*flag) != own_family)
    .collect();
    let last_key_index = (region_start..commands.len())
        .rev()
        .find(|&index| keyboard_info(&commands[index]).is_some());
    let origin_at = |index: usize| {
        origins
            .iter()
            .find(|(at, _)| *at == index)
            .map(|(_, origin)| *origin)
    };
    // How exactly the modifier families held at a main-key
    // press match the chord — see the doc comment for the
    // tiers. `None` is a press that cannot be the trigger.
    let tier_at = |index: usize| -> Option<u8> {
        let held: Vec<HotkeyModifiers> = held_modifier_families(commands, index)
            .into_iter()
            .filter(|flag| Some(*flag) != own_family)
            .collect();
        if held == expected {
            Some(0)
        } else if expected.iter().all(|flag| held.contains(flag)) {
            Some(1)
        } else if !held.is_empty() && held.iter().all(|flag| expected.contains(flag)) {
            Some(2)
        } else if held.is_empty() && last_key_index == Some(index) {
            Some(3)
        } else {
            None
        }
    };
    // Rank candidate main-key presses: (tier, matched,
    // tail-most). See the doc comment for the tiers.
    let mut best: Option<(u8, bool, std::cmp::Reverse<usize>, usize)> = None;
    for index in region_start..commands.len() {
        let Some((vk, KeyboardEventType::KeyDown)) = keyboard_info(&commands[index]) else {
            continue;
        };
        if !trigger_key_matches(vk, trigger.key) {
            continue;
        }
        let Some(tier) = tier_at(index) else {
            continue;
        };
        let downs_from = (index..commands.len())
            .filter(|&i| {
                matches!(keyboard_info(&commands[i]), Some((code, KeyboardEventType::KeyDown)) if trigger_key_matches(code, trigger.key))
            })
            .count();
        let ups_after = (index + 1..commands.len())
            .filter(|&i| {
                matches!(keyboard_info(&commands[i]), Some((code, KeyboardEventType::KeyUp)) if trigger_key_matches(code, trigger.key))
            })
            .count();
        let ranked = (
            tier,
            ups_after >= downs_from,
            std::cmp::Reverse(index),
            index,
        );
        if best.is_none_or(|current| ranked < current) {
            best = Some(ranked);
        }
    }
    let Some((candidate_tier, _, _, ranked_candidate)) = best else {
        return false;
    };
    // A fresh ranked candidate with an earlier press of the
    // chord behind only delay, mouse, and modifier rows:
    // the earlier press is the one that fired the hotkey
    // and this candidate is the genuine re-press queued
    // after it (see the doc comment). A genuine partner
    // row or another key's event between the presses ends
    // the scan — that content separates the holds in the
    // list already. Unmarked and repeat candidates keep
    // the ranked choice.
    let mut candidate = ranked_candidate;
    if origin_at(candidate) == Some(PressOrigin::Fresh) {
        let mut index = candidate;
        while index > region_start {
            index -= 1;
            match keyboard_info(&commands[index]) {
                Some((vk, KeyboardEventType::KeyDown)) if trigger_key_matches(vk, trigger.key) => {
                    if tier_at(index).is_some_and(|tier| tier <= candidate_tier) {
                        candidate = index;
                    }
                }
                Some((vk, _))
                    if trigger_key_matches(vk, trigger.key) || Recorder::is_modifier_vk(vk) => {}
                Some(_) => break,
                None => {
                    if is_genuine_partner_row(&commands[index]) {
                        break;
                    }
                    let locked = commands[index].lock().unwrap_or_else(|e| e.into_inner());
                    if !locked.is_delay_command() && locked.mouse_event_code().is_none() {
                        break;
                    }
                }
            }
        }
    }
    let mut doomed: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    // The press segment: every main-key press of this hold —
    // back to the previous release (auto-repeats and presses
    // split by genuine rows queued mid-hold), and forward
    // over delay/mouse/modifier rows only, so a genuine
    // re-press behind a genuine key survives. A neighbouring
    // press joins the segment only while the families held
    // at it fit the chord (a subset, for a modifier released
    // mid-hold, or the candidate's own held set, for a
    // superset trigger): a genuine re-press with an extra
    // modifier held is a different chord and stays.
    let candidate_held: Vec<HotkeyModifiers> = held_modifier_families(commands, candidate)
        .into_iter()
        .filter(|flag| Some(*flag) != own_family)
        .collect();
    let joins_segment = |index: usize| {
        let held: Vec<HotkeyModifiers> = held_modifier_families(commands, index)
            .into_iter()
            .filter(|flag| Some(*flag) != own_family)
            .collect();
        held == candidate_held || held.iter().all(|flag| expected.contains(flag))
    };
    // Origin boundaries on the backward scan: a fresh
    // candidate begins its own hold, so no earlier press
    // joins it; a repeat or unmarked candidate takes the
    // presses of its hold back to and including the fresh
    // press that began it, and no press ahead of that.
    // Unmarked presses join as before.
    let mut segment_closed = origin_at(candidate) == Some(PressOrigin::Fresh);
    let mut index = candidate;
    loop {
        if let Some((vk, event)) = keyboard_info(&commands[index]) {
            if trigger_key_matches(vk, trigger.key) {
                if event == KeyboardEventType::KeyUp && index != candidate {
                    break;
                }
                if event == KeyboardEventType::KeyDown && index != candidate {
                    if !segment_closed && joins_segment(index) {
                        doomed.insert(index);
                    }
                    if origin_at(index) == Some(PressOrigin::Fresh) {
                        segment_closed = true;
                    }
                }
            }
        }
        if index == region_start {
            break;
        }
        index -= 1;
    }
    doomed.insert(candidate);
    let mut index = candidate + 1;
    while index < commands.len() {
        match keyboard_info(&commands[index]) {
            Some((vk, KeyboardEventType::KeyDown)) if trigger_key_matches(vk, trigger.key) => {
                // A fresh press is a genuine re-press, not
                // auto-repeat of the trigger hold: it and
                // its hold stay.
                if origin_at(index) == Some(PressOrigin::Fresh) || !joins_segment(index) {
                    break;
                }
                doomed.insert(index);
            }
            Some((vk, KeyboardEventType::KeyUp)) if trigger_key_matches(vk, trigger.key) => {
                break;
            }
            Some((vk, _)) if Recorder::is_modifier_vk(vk) => {}
            Some(_) => break,
            None => {
                let locked = commands[index].lock().unwrap_or_else(|e| e.into_inner());
                if !locked.is_delay_command() && locked.mouse_event_code().is_none() {
                    break;
                }
            }
        }
        index += 1;
    }
    // The hold's release, when it drained too — even behind
    // a genuine key queued while the trigger was still
    // held. A genuine re-press of the key first means the
    // release behind it is that press's, not the trigger's.
    for index in candidate + 1..commands.len() {
        match keyboard_info(&commands[index]) {
            Some((vk, KeyboardEventType::KeyUp)) if trigger_key_matches(vk, trigger.key) => {
                doomed.insert(index);
                break;
            }
            Some((vk, KeyboardEventType::KeyDown))
                if trigger_key_matches(vk, trigger.key) && !doomed.contains(&index) =>
            {
                break;
            }
            _ => {}
        }
    }
    // The chord's modifier families: partnerless downs of
    // the still-open segment at the candidate press go,
    // with their release when it drained; a modifier
    // genuinely chorded with kept content between its press
    // and release stays, as do repeat downs queued after
    // the candidate while the family was still held.
    let mut families = expected.clone();
    if let Some(family) = own_family {
        if !families.contains(&family) {
            families.push(family);
        }
    }
    for family in families {
        if Some(family) == own_family {
            continue; // the main-key segment above owns it
        }
        let segment_start = (0..=candidate)
            .rev()
            .find(|&i| {
                matches!(keyboard_info(&commands[i]), Some((vk, KeyboardEventType::KeyUp)) if modifier_family(vk) == Some(family))
            })
            .map_or(0, |i| i + 1);
        let downs: Vec<usize> = (segment_start..=candidate)
            .filter(|&i| {
                matches!(keyboard_info(&commands[i]), Some((vk, KeyboardEventType::KeyDown)) if modifier_family(vk) == Some(family))
            })
            .collect();
        if downs.is_empty() {
            continue;
        }
        let release = (candidate + 1..commands.len()).find(|&i| {
            matches!(keyboard_info(&commands[i]), Some((vk, KeyboardEventType::KeyUp)) if modifier_family(vk) == Some(family))
        });
        // Partner content after the candidate press counts
        // only when the family's release drained behind it,
        // proving the modifier was still held over that
        // content; without a release, the modifier may have
        // been let go (its release gated by the pause/stop)
        // before the genuine rows queued, and keeping its
        // press would chord them at playback.
        let partner_end = release.unwrap_or(candidate);
        let has_partner = (downs[0] + 1..partner_end)
            .any(|i| !doomed.contains(&i) && is_genuine_partner_row(&commands[i]));
        if has_partner {
            continue;
        }
        doomed.extend(downs);
        if let Some(release) = release {
            doomed.insert(release);
        }
        // Repeat downs of the still-held family queued after
        // the candidate, before any release of it.
        for i in candidate + 1..release.unwrap_or(commands.len()) {
            if matches!(keyboard_info(&commands[i]), Some((vk, KeyboardEventType::KeyDown)) if modifier_family(vk) == Some(family))
            {
                doomed.insert(i);
            }
        }
    }
    if doomed.is_empty() {
        return false;
    }
    for index in doomed.iter().rev() {
        commands.remove(*index);
    }
    drop_delays_left_alone(commands);
    true
}

/// The modifier family a VK belongs to, as its
/// [`HotkeyModifiers`] flag — generic and sided spellings
/// of Shift/Ctrl/Alt and Win/Command alike.
fn modifier_family(vk: i32) -> Option<HotkeyModifiers> {
    match vk {
        16 | 160 | 161 => Some(HotkeyModifiers::SHIFT),
        17 | 162 | 163 => Some(HotkeyModifiers::CONTROL),
        18 | 164 | 165 => Some(HotkeyModifiers::ALT),
        91 | 92 => Some(HotkeyModifiers::WIN),
        _ => None,
    }
}

/// Whether a recorded key event is the trigger's main key:
/// exact VK, or the canonical spelling of the same physical
/// key (generic modifier vs its left-hand variant, Print
/// vs Snapshot).
fn trigger_key_matches(recorded_vk: i32, trigger_key: i32) -> bool {
    canonical_hotkey_vk(recorded_vk) == canonical_hotkey_vk(trigger_key)
}

/// Modifier families held just before `index`: a family
/// with more recorded presses than releases ahead of it.
fn held_modifier_families(commands: &[SharedCommand], index: usize) -> Vec<HotkeyModifiers> {
    let mut counts: Vec<(HotkeyModifiers, i32)> = Vec::new();
    for cmd in &commands[..index] {
        let Some((vk, event)) = keyboard_info(cmd) else {
            continue;
        };
        let Some(family) = modifier_family(vk) else {
            continue;
        };
        let entry = match counts.iter_mut().find(|(flag, _)| *flag == family) {
            Some(entry) => entry,
            None => {
                counts.push((family, 0));
                counts.last_mut().expect("just pushed")
            }
        };
        match event {
            KeyboardEventType::KeyDown => entry.1 += 1,
            KeyboardEventType::KeyUp => entry.1 = (entry.1 - 1).max(0),
            KeyboardEventType::KeyPress => {}
        }
    }
    // Fixed family order so set comparison is plain equality.
    [
        HotkeyModifiers::ALT,
        HotkeyModifiers::CONTROL,
        HotkeyModifiers::SHIFT,
        HotkeyModifiers::WIN,
    ]
    .into_iter()
    .filter(|flag| {
        counts
            .iter()
            .any(|(family, count)| family == flag && *count > 0)
    })
    .collect()
}

/// Whether a row is genuine partner content for a modifier
/// press — the [`has_genuine_partner_after`] row test,
/// shared with the identity trim's bounded scan.
fn is_genuine_partner_row(cmd: &SharedCommand) -> bool {
    if let Some((code, event)) = keyboard_info(cmd) {
        event == KeyboardEventType::KeyDown && !Recorder::is_modifier_vk(code)
    } else {
        matches!(
            cmd.lock()
                .unwrap_or_else(|e| e.into_inner())
                .mouse_event_code(),
            Some(
                MouseEventCodes::LeftButtonDown
                    | MouseEventCodes::RightButtonDown
                    | MouseEventCodes::MiddleButtonDown
                    | MouseEventCodes::Wheel
                    | MouseEventCodes::HorizontalWheel
                    | MouseEventCodes::Other(515 | 518 | 521 | 523 | 525)
            )
        )
    }
}

/// Index of the tail-most non-modifier key event reachable
/// past delay, mouse, and modifier rows — the trigger main
/// key buried behind rows queued after its press (see
/// [`remove_last_key_event`]). A non-input command shields
/// whatever sits ahead of it and ends the scan.
fn buried_trigger_key(commands: &[SharedCommand]) -> Option<usize> {
    for (index, cmd) in commands.iter().enumerate().rev() {
        if let Some((key_code, _event)) = keyboard_info(cmd) {
            if Recorder::is_modifier_vk(key_code) {
                continue;
            }
            return Some(index);
        }
        let cmd = cmd.lock().unwrap_or_else(|e| e.into_inner());
        if !cmd.is_delay_command() && cmd.mouse_event_code().is_none() {
            return None;
        }
    }
    None
}

/// Index of the earliest modifier key event in the tail
/// segment reachable past delay, mouse, and modifier rows —
/// the segment a modifier-only trigger's press or tap sits
/// in (see [`remove_last_key_event`]). A non-modifier key
/// event or a non-input command shields whatever sits ahead
/// of it and ends the scan.
fn tail_modifier_segment_start(commands: &[SharedCommand]) -> Option<usize> {
    let mut start = None;
    for (index, cmd) in commands.iter().enumerate().rev() {
        if let Some((key_code, _event)) = keyboard_info(cmd) {
            if !Recorder::is_modifier_vk(key_code) {
                break;
            }
            start = Some(index);
            continue;
        }
        let cmd = cmd.lock().unwrap_or_else(|e| e.into_inner());
        if !cmd.is_delay_command() && cmd.mouse_event_code().is_none() {
            break;
        }
    }
    start
}

/// Whether a genuine partner for a modifier press sits
/// after `index`: a non-modifier key press, a mouse button
/// press, or a wheel tick. Delays, bare mouse moves,
/// modifier events, and releases do not give the modifier a
/// genuine chord to belong to.
fn has_genuine_partner_after(commands: &[SharedCommand], index: usize) -> bool {
    commands[index + 1..].iter().any(is_genuine_partner_row)
}

/// Removes the modifier segment of a modifier-only trigger
/// buried behind delay/move rows — see
/// [`remove_last_key_event`]. The tail-most key event
/// decides the shape: a press is the trigger's unmatched
/// down (auto-repeats included), a release is its drained
/// tap. A modifier genuinely chorded with kept content
/// survives either way.
fn remove_buried_modifier_only_trigger(commands: &mut Vec<SharedCommand>) -> bool {
    let Some(segment_start) = tail_modifier_segment_start(commands) else {
        return false;
    };
    let tail_event = commands[segment_start..]
        .iter()
        .filter_map(keyboard_info)
        .last()
        .map(|(_key_code, event)| event);
    match tail_event {
        Some(KeyboardEventType::KeyUp) => {
            // The tap first, then any still-unmatched press
            // ahead of it (the chord's other modifier, or an
            // auto-repeat press the balanced tap left behind):
            // an orphan down chords whatever records after
            // resume, while a press with a genuine partner
            // after it is protected by the partner check.
            let tap_removed = remove_buried_modifier_tap(commands);
            let press_removed = remove_partnerless_modifier_downs_in_tail_segment(commands);
            tap_removed || press_removed
        }
        Some(KeyboardEventType::KeyDown) => {
            remove_partnerless_modifier_downs_in_tail_segment(commands)
        }
        _ => false,
    }
}

/// Removes a balanced modifier tap at the tail — the
/// modifier-only trigger's press and release, both drained
/// and buried behind delay/move rows. Only the last
/// balanced group goes: a completed genuine tap ahead of
/// it survives, and a tap with genuine partner content in
/// it (a kept click or wheel tick between its halves) is
/// a genuine chord, not the trigger's.
fn remove_buried_modifier_tap(commands: &mut Vec<SharedCommand>) -> bool {
    let Some(segment_start) = tail_modifier_segment_start(commands) else {
        return false;
    };
    let key_indices: Vec<usize> = (segment_start..commands.len())
        .filter(|&index| keyboard_info(&commands[index]).is_some())
        .collect();
    // Walk back from the tail release, balancing releases
    // against presses per modifier, until the group closes.
    // An unmatched press first means the tail release pairs
    // with nothing in the segment — not a tap to remove.
    let mut needs: Vec<(i32, usize)> = Vec::new();
    let mut group_start = None;
    for (position, &index) in key_indices.iter().enumerate().rev() {
        let Some((key_code, event)) = keyboard_info(&commands[index]) else {
            continue;
        };
        match event {
            KeyboardEventType::KeyUp => {
                match needs.iter_mut().find(|(vk, _count)| *vk == key_code) {
                    Some((_vk, count)) => *count += 1,
                    None => needs.push((key_code, 1)),
                }
            }
            KeyboardEventType::KeyDown => {
                let Some((_vk, count)) = needs.iter_mut().find(|(vk, _count)| *vk == key_code)
                else {
                    break;
                };
                if *count == 0 {
                    break;
                }
                *count -= 1;
                if needs.iter().all(|(_vk, count)| *count == 0) {
                    group_start = Some(position);
                    break;
                }
            }
            KeyboardEventType::KeyPress => break,
        }
    }
    let Some(group_start) = group_start else {
        return false;
    };
    if has_genuine_partner_after(commands, key_indices[group_start]) {
        return false;
    }
    for &index in key_indices[group_start..].iter().rev() {
        commands.remove(index);
    }
    true
}

/// [`remove_partnerless_modifier_downs`] restricted to the
/// tail segment: a modifier press shielded by a non-input
/// command or a non-modifier key event is not the buried
/// trigger's to remove.
fn remove_partnerless_modifier_downs_in_tail_segment(commands: &mut Vec<SharedCommand>) -> bool {
    let Some(segment_start) = tail_modifier_segment_start(commands) else {
        return false;
    };
    let mut doomed: Vec<usize> = Vec::new();
    for vk in [16, 17, 18, 91, 92, 160, 161, 162, 163, 164, 165] {
        let segment_after_release = commands
            .iter()
            .rposition(|cmd| keyboard_info(cmd) == Some((vk, KeyboardEventType::KeyUp)))
            .map_or(0, |index| index + 1);
        let downs: Vec<usize> = commands[segment_after_release..]
            .iter()
            .enumerate()
            .filter(|(_, cmd)| keyboard_info(cmd) == Some((vk, KeyboardEventType::KeyDown)))
            .map(|(index, _)| segment_after_release + index)
            .filter(|&index| index >= segment_start)
            .collect();
        let Some(&first_down) = downs.first() else {
            continue;
        };
        if !has_genuine_partner_after(commands, first_down) {
            doomed.extend(downs);
        }
    }
    doomed.sort_unstable();
    for index in doomed.iter().rev() {
        commands.remove(*index);
    }
    !doomed.is_empty()
}

/// Removes the press rows belonging to the trigger event
/// just removed at index `at` — see [`remove_last_key_event`].
/// A removed release takes its matching press, reachable
/// past delay, mouse, and modifier rows (the chord modifier
/// may release first); a removed press takes the auto-repeat
/// presses ahead of it. Repeat presses are separated from
/// each other only by delay/move rows: a click, wheel tick,
/// modifier, or other key event between two presses of the
/// same key makes the earlier one a genuine holder or tap
/// that survives.
fn remove_trigger_press_segment(
    commands: &mut Vec<SharedCommand>,
    key_code: i32,
    event: KeyboardEventType,
    at: usize,
) -> bool {
    let mut doomed: Vec<usize> = Vec::new();
    let mut index = at;
    if event == KeyboardEventType::KeyUp {
        // Skip to the matching press; anything else first
        // means the press is not this release's to remove.
        let mut matched = false;
        while index > 0 {
            index -= 1;
            if keyboard_info(&commands[index]) == Some((key_code, KeyboardEventType::KeyDown)) {
                doomed.push(index);
                matched = true;
                break;
            }
            if let Some((code, _event)) = keyboard_info(&commands[index]) {
                if !Recorder::is_modifier_vk(code) {
                    break;
                }
                continue;
            }
            let cmd = commands[index].lock().unwrap_or_else(|e| e.into_inner());
            if !cmd.is_delay_command() && cmd.mouse_event_code().is_none() {
                break;
            }
        }
        if !matched {
            return false;
        }
    } else if event != KeyboardEventType::KeyDown {
        return false;
    }
    // Auto-repeat presses ahead of the removed press (or of
    // the matching press just collected), separated only by
    // delay/move rows.
    while index > 0 {
        index -= 1;
        if keyboard_info(&commands[index]) == Some((key_code, KeyboardEventType::KeyDown)) {
            doomed.push(index);
            continue;
        }
        let cmd = commands[index].lock().unwrap_or_else(|e| e.into_inner());
        let delay_or_move =
            cmd.is_delay_command() || cmd.mouse_event_code() == Some(MouseEventCodes::Move);
        if !delay_or_move {
            break;
        }
    }
    for index in doomed.iter().rev() {
        commands.remove(*index);
    }
    !doomed.is_empty()
}

/// Whether any command is genuine recorded content a leading
/// modifier could belong to — see [`remove_last_key_event`].
/// Delays, bare mouse moves, and modifier key events alone do
/// not make the leading modifier a genuine chord.
fn has_genuine_content(commands: &[SharedCommand]) -> bool {
    commands.iter().any(|cmd| {
        if let Some((key_code, _event)) = keyboard_info(cmd) {
            return !Recorder::is_modifier_vk(key_code);
        }
        let cmd = cmd.lock().unwrap_or_else(|e| e.into_inner());
        !cmd.is_delay_command() && cmd.mouse_event_code() != Some(MouseEventCodes::Move)
    })
}

/// Drops a remainder of nothing but delays, returning how
/// many went. After a pause/stop trim removes the trigger
/// click or chord, delays left alone timed only that
/// trigger — the wait before its press and the hold between
/// its halves — so keeping them would record a lone delay
/// at stop or a spurious leading wait after resume. A delay
/// alongside any kept command is genuine timing and stays.
fn drop_delays_left_alone(commands: &mut Vec<SharedCommand>) -> usize {
    let all_delays = !commands.is_empty()
        && commands.iter().all(|cmd| {
            cmd.lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_delay_command()
        });
    if all_delays {
        let removed = commands.len();
        commands.clear();
        removed
    } else {
        0
    }
}

/// Removes still-unmatched modifier downs that have no
/// genuine partner after them — see [`remove_last_key_event`].
/// The unmatched segment of each modifier starts after its
/// latest recorded release, so a completed earlier tap is
/// untouched; auto-repeat downs in the segment all go. A
/// partner is a non-modifier key press, a mouse button
/// press, or a wheel tick: delays, bare mouse moves,
/// modifier events, and releases do not give the modifier a
/// genuine chord to belong to.
fn remove_partnerless_modifier_downs(commands: &mut Vec<SharedCommand>) -> bool {
    let mut doomed: Vec<usize> = Vec::new();
    for vk in [16, 17, 18, 91, 92, 160, 161, 162, 163, 164, 165] {
        let segment_start = commands
            .iter()
            .rposition(|cmd| keyboard_info(cmd) == Some((vk, KeyboardEventType::KeyUp)))
            .map_or(0, |index| index + 1);
        let downs: Vec<usize> = commands[segment_start..]
            .iter()
            .enumerate()
            .filter(|(_, cmd)| keyboard_info(cmd) == Some((vk, KeyboardEventType::KeyDown)))
            .map(|(index, _)| segment_start + index)
            .collect();
        let Some(&first_down) = downs.first() else {
            continue;
        };
        if !has_genuine_partner_after(commands, first_down) {
            doomed.extend(downs);
        }
    }
    doomed.sort_unstable();
    for index in doomed.iter().rev() {
        commands.remove(*index);
    }
    !doomed.is_empty()
}

/// Drops up to 2 click down/up events so the strip button
/// that triggered pause/stop isn't captured. Scans the whole
/// list and does not stop at the first non-matching command,
/// so a delay, move, or wheel event between the press and
/// its release does not shield either half. Qualifying codes
/// are Left* when buttons are not swapped and Right* when
/// `mouse_buttons_swapped` — matching the swap already
/// applied to stored commands — plus the double-click press
/// form (see `is_mouse_click_code`). Middle button, move,
/// and wheel codes never qualify. Returns the number of
/// commands removed.
///
/// The scan reaches index 0: pausing or stopping before
/// anything genuine was recorded leaves only the strip click
/// (the pair, the pair split by its delay/move/wheel, the
/// double-click press form, or a lone press), and leaving
/// its press in place would orphan a mouse-down that the
/// resume click's release — or pause-held pairing at `stop`
/// — completes into a recorded click on the strip. Callers
/// only trim on the strip pause/stop path with the gate
/// pinned at the trigger press, so the qualifying tail
/// events are the trigger's; with both halves present the
/// cap of 2 keeps an earlier genuine click, drag,
/// double-click, or wheel event intact, and a lone trigger
/// press (its release never reached the list) removes only
/// itself instead of eating a genuine release ahead of it.
/// If nothing but delays remains, they timed only the strip
/// click and are dropped as well (counted in the return), so
/// a stop records no lone delay and a resume starts fresh;
/// a delay alongside kept content is genuine timing.
///
/// Gated on `Settings.EnableMouseRecording`.
pub fn remove_last_mouse_clicks(
    commands: &mut Vec<SharedCommand>,
    mouse_buttons_swapped: bool,
    enable_mouse_recording: bool,
) -> usize {
    if commands.is_empty() || !enable_mouse_recording {
        return 0;
    }
    let mut removed = 0usize;
    for num2 in (0..commands.len()).rev() {
        if removed >= 2 {
            break;
        }
        let code = commands[num2]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mouse_event_code();
        if let Some(code) = code {
            if is_mouse_click_code(code, mouse_buttons_swapped) {
                // A press as the first qualifying event from the
                // tail is a lone trigger press: its release is
                // not in the list, so nothing ahead of it is
                // the trigger's to remove.
                let lone_press = removed == 0
                    && matches!(
                        code,
                        MouseEventCodes::LeftButtonDown
                            | MouseEventCodes::RightButtonDown
                            | MouseEventCodes::Other(515)
                    );
                removed += 1;
                commands.remove(num2);
                if lone_press {
                    break;
                }
            }
        }
    }
    if removed > 0 {
        removed += drop_delays_left_alone(commands);
    }
    removed
}

/// Wheel-scroll parameters for [`Recorder::on_mouse_wheel`] — bundles the
/// platform-specific bits so the call stays readable.
#[derive(Debug, Clone, Copy)]
pub struct WheelScroll {
    /// `MouseEventCodes::Wheel` or `HorizontalWheel`.
    pub code: MouseEventCodes,
    /// Platform raw scroll amount — on Windows the
    /// [`windows_wheel_field_delta`] result (`(int)mouseData / 65536`,
    /// low MK_* word included per the specification); the macOS
    /// `kCGScrollWheelEventDeltaAxis1` value otherwise.
    pub raw_delta: i32,
    /// Normalizes `raw_delta` to WHEEL_DELTA units — [`WINDOWS_WHEEL_DELTA`]
    /// (120) on Windows; macOS uses its own scale (see `MacInputRecorder`).
    pub units_per_notch: i32,
    /// `true` = macOS behaviour (`UseCurrentPositionIgnoreXY`, no coords);
    /// `false` = Windows behaviour (coords recorded via `RecordingMouse`).
    pub use_current_position: bool,
}

// ---------- Recorder state machine (WinInputHook / MacInputRecorder) ----------

/// Port of `IInputRecorder` — the contract platform input
/// backends implement on top of [`Recorder`]. `host`/`settings` are explicit
/// parameters where the specified reaches ambient statics (`Host`, `Settings`).
pub trait InputRecorder {
    fn is_recording(&self) -> bool;
    fn is_paused(&self) -> bool;

    /// `event Action CommandsChanged` — fired after each recorded command
    /// (never for `DELAY` inserts, matching the specified behaviour `Add` vs `AddDelay`).
    fn set_commands_changed(&mut self, callback: Option<Box<dyn FnMut() + Send>>);

    /// Install platform hooks and begin recording. Returns false when the
    /// hook could not be installed (`Start()` bool). The core [`Recorder`]
    /// always succeeds; platform backends AND their hook result with this.
    fn start(&mut self, host: &dyn PlatformHost) -> bool;
    fn pause(&mut self);
    /// Clears `just_resumed` bookkeeping and resets the delay clock.
    fn resume(&mut self, host: &dyn PlatformHost);
    /// `RecordForm.Clear` — empties the recorded list; recording continues.
    fn clear(&mut self);
    /// Drop the hotkey's own key event (`_hkPause_Pressed`).
    fn trim_last_key_event(&mut self, settings: &Settings);
    /// [`InputRecorder::trim_last_key_event`] with the chord
    /// that fired known, so a genuine key queued after the
    /// trigger press is not eaten in its place — see
    /// [`remove_last_key_event_for_trigger`]. Backends that
    /// only wrap a [`Recorder`] forward this; the default
    /// keeps the list-only trim.
    fn trim_last_key_event_for_trigger(
        &mut self,
        settings: &Settings,
        _trigger: Option<TriggerChord>,
    ) {
        self.trim_last_key_event(settings);
    }
    /// Drop trailing click down/up events (pause/stop buttons).
    fn trim_last_mouse_clicks(&mut self, host: &dyn PlatformHost, settings: &Settings);
    /// Stop recording; trailing `DELAY` commands are trimmed (RemoveLastDelays).
    fn stop(&mut self) -> Vec<SharedCommand>;
}

/// How the most recent primary-button press was treated — see
/// `Recorder::last_primary_click`.
#[derive(Debug, Clone, Copy)]
enum LastPrimaryClick {
    /// Recorded under this effective L/R swap.
    Recorded { swapped: bool },
    /// Dropped by the mouse-recording filter; nothing of this
    /// click is in the command list to trim.
    Filtered,
}

/// Shared recording state machine — the parts of `WinInputHook` /
/// `MacInputRecorder` that are platform-independent: command accumulation,
/// delay insertion, pause/resume gating, keyup suppression and the
/// `CommandsChanged` notification. Platform backends own the actual OS hooks
/// and translate raw events into the `on_*` calls below.
pub struct Recorder {
    commands: Vec<SharedCommand>,
    mouse: RecordingMouse,
    recording: bool,
    paused: bool,
    /// First keyup after start/resume is dropped (see module docs).
    just_resumed: bool,
    /// Mouse analogue of `just_resumed`: a button release with
    /// no recorded press drops after start/resume. Kept
    /// separate because mouse events never clear `just_resumed`
    /// (the start/resume chord's keyup must still drop after a
    /// click), while a recorded button press — a double-click
    /// press form included, whose release has no plain
    /// button-down row to pair against — clears this one, so
    /// its release records in a mouse-only session.
    just_resumed_mouse: bool,
    last_event_ms: i64,
    /// Floor for event timestamps: hook procs stamp `GetTickCount64`
    /// at event time, which can precede the `input_source_ready`
    /// re-stamp (the proc ran before the tap reported ready). Without
    /// a floor, such an event rewinds `last_event_ms` and the NEXT
    /// event's DELAY absorbs the whole pre-ready gap. The floor
    /// binds only once the baseline reaches it (see `add_delay`):
    /// while the baseline is still a pre-ready event, a late-delivered
    /// pre-ready event keeps its real inter-event gap. `i64::MIN`
    /// until the first ready stamp.
    ready_floor_ms: i64,
    /// Epoch floor for hook-channel feeds: tick at the current
    /// segment's `start`/`resume`. A hook event stamped before it
    /// was enqueued in an earlier segment and delivered late
    /// (flush-barrier timeout, dispatcher backlog) — recording it
    /// would resurrect the trimmed pause/stop chord or pollute the
    /// next session. Delivery while paused/stopped-but-not-final
    /// still passes (stamp >= segment start), preserving the
    /// drain-before-trim ordering.
    hook_epoch_floor_ms: i64,
    /// No live session is accepting hook deliveries: true before the
    /// first `start` and after `stop()` finalizes the command list,
    /// so late (or never-started) hook deliveries cannot append to
    /// it. Cleared by `start`; `mark_stopped` deliberately leaves it
    /// clear so the pre-stop drain still reaches the trim.
    hook_finalized: bool,
    /// Keys/buttons pressed while their recording filter
    /// (`enable_keyboard_recording` / `enable_mouse_recording`) was
    /// off and not yet released. The filter can toggle mid-hold
    /// (live settings snapshot per event), so pairing must survive
    /// the toggle both ways: a release whose press was filtered
    /// drops instead of recording as an orphan up, and a release
    /// whose press WAS recorded records even after the filter
    /// turns off, or the key/button stays down at playback.
    /// Raw (unswapped) button press codes, `Other(525)` folded to
    /// `Other(523)`.
    filtered_keys_down: Vec<i32>,
    filtered_buttons_down: Vec<MouseEventCodes>,
    /// Recorded modifier keys (VK 16/17/18, 91/92 and 160-165)
    /// still held whose chord partner press — another modifier, a
    /// non-modifier key, a mouse button, a wheel tick — was
    /// dropped by a recording filter toggled
    /// mid-chord. Pairing alone would leave a bare modifier tap
    /// in the macro (the partner the user actually pressed is
    /// missing), so at the modifier release the recorded down is
    /// removed and the release dropped — unless a partner was
    /// recorded after the filtered one, in which case the chord
    /// stands with that partner. The mirror case needs no state:
    /// a recorded partner whose modifier press was filtered out
    /// synthesizes the modifier down from `filtered_keys_down`
    /// (see `synthesize_filtered_modifiers`).
    split_chord_modifiers: Vec<i32>,
    /// Keys whose recorded down was still unmatched when a
    /// pause began (recomputed at resume, after the split-chord
    /// cleanup and any pause trim). Such a key may have been released
    /// during the pause, where the gate dropped its release,
    /// leaving the down to chord every later command at
    /// playback; or it may still be held, in which case its
    /// next down is auto-repeat. The event stream cannot tell
    /// the two apart and no backend reports physical key state,
    /// so the first down after resume synthesizes the missing
    /// release before recording — in the held-through case that
    /// is a release plus immediate re-press with no intervening
    /// command and the down (repeat) count preserved, which
    /// plays back as the same repeated press, while in the
    /// released case it pairs the orphan. A release arriving
    /// first pairs normally and clears the mark; only the first
    /// down after resume is normalized, later auto-repeat
    /// records plainly. Modifiers are included: split-chord
    /// handling only owns a modifier whose partner was filtered
    /// out (its down is dropped at resume, so it is never
    /// marked), while a modifier with a recorded partner — or
    /// no partner at all — orphans exactly like a plain key. A
    /// mark still present at `stop` (never re-pressed, never
    /// released after the resume) appends the missing release
    /// there instead of ending the macro as an orphan down;
    /// marking at `pause` covers stopping while still paused.
    /// Cleared at start and on `clear()`.
    pause_held_keys: Vec<i32>,
    /// Mouse analogue of `pause_held_keys`: stored release codes
    /// (L/R/M button-up, side already pinned by the recorded
    /// press in the list) whose recorded press was still
    /// unmatched when a pause began, recomputed at resume. A
    /// re-press already synthesizes the missing release (see
    /// `on_mouse_button_inner`) and a release after resume pairs
    /// normally; either consumes the mark, so a button pressed
    /// after the resume and held at `stop` keeps the
    /// faithful-capture behaviour. A mark still present at
    /// `stop` appends the missing release there — in place
    /// (`use_current_position_ignore_xy`), since `stop` has no
    /// cursor position and the holder point would teleport the
    /// cursor back — instead of ending the macro as an orphan
    /// down that keeps dragging at playback. Double-click
    /// (515/518/521) and side-button (523/525) presses inject
    /// no button at playback, so they are never marked.
    /// Cleared at start and on `clear()`.
    pause_held_buttons: Vec<MouseEventCodes>,
    /// Stored release code pinned at each recorded button press,
    /// keyed by the raw (unswapped, double-click-folded) press
    /// code. `invert_mouse_buttons` and the OS button swap are
    /// read live per event, so either can toggle mid-hold; the
    /// release must pair with the side the press was stored as,
    /// not the side the live settings would store it as now, or
    /// playback leaves the pressed button down and fires a stray
    /// release of the other button.
    recorded_buttons_down: Vec<(MouseEventCodes, MouseEventCodes)>,
    /// Coordinate frame pinned at the first recorded press of
    /// the current drag, and the raw (double-click-folded) press
    /// codes still held in it. Moves, wheel ticks, further
    /// presses and releases record in the pinned frame until the
    /// last held button releases (see the module docs), so a
    /// drag crossing the foreground rect boundary does not mix
    /// relative and absolute coordinates. Survives pause/resume
    /// like the recorded press it belongs to; cleared at start,
    /// on `clear()`, and when a trim removes the pinned press.
    drag_frame: Option<DragFrame>,
    drag_buttons: Vec<MouseEventCodes>,
    /// Most recent primary-button press and how it was treated.
    /// The pause/stop trim qualifies the trigger click by the
    /// effective L/R swap at that press — the side the press
    /// (and its pinned release) was stored as — not by the live
    /// swap: toggling `invert_mouse_buttons` or the OS button
    /// swap between the trigger press and the trim would
    /// otherwise leave the trigger click in the macro and eat an
    /// earlier genuine click stored on the opposite side. The
    /// trim gate pins the same way: a recorded press trims even
    /// if `enable_mouse_recording` turned off before the trim,
    /// and a filtered-out press never trims even if the filter
    /// turned back on, or the trim eats a genuine click in
    /// place of the unrecorded trigger. `None` until a primary
    /// press arrives this session (the trim then falls back to
    /// the live swap and gate); survives `clear()` like the
    /// pins above.
    last_primary_click: Option<LastPrimaryClick>,
    /// Whether the most recent key press was recorded (`true`) or
    /// dropped by the keyboard-recording filter (`false`). The
    /// pause/stop key trim pins its gate at that press — the
    /// trigger chord's last press is the command-list tail the
    /// trim removes — not at the live
    /// `enable_keyboard_recording`: turning the filter off after
    /// a recorded trigger press would leave the chord in the
    /// macro, and turning it back on after a filtered-out
    /// trigger press would make the trim eat an earlier genuine
    /// key event in its place. Releases never move the pin: a
    /// pairing release records despite the filter, and the
    /// trigger release is gated by the pause/stop itself.
    /// `None` until a key press arrives this session (the trim
    /// then falls back to the live gate); survives `clear()`
    /// like the pins above.
    last_key_press_recorded: Option<bool>,
    /// Keys the input feed has seen pressed and not yet
    /// released, and keys that were down when the gate last
    /// closed (pause/stop), whose release and re-press may
    /// have passed unseen. Together they mark each recorded
    /// press with its [`PressOrigin`] for the pause/stop
    /// trim: a press of a key in neither set is fresh, a
    /// press of a key in the first is auto-repeat, and a
    /// press of a key in the second is unmarked (origin
    /// unknown) until a release resolves it. Filtered and
    /// skipped events still update both sets — the feed saw
    /// them even when no row was recorded. Cleared at
    /// `start`; the sets survive `clear()` like the filter
    /// pins, since the keys are still physically held.
    observed_keys_down: Vec<i32>,
    uncertain_keys_down: Vec<i32>,
    /// The gate has reopened (`start`, or `resume` from a
    /// pause) since it last closed, and the keys whose
    /// origin uncertainty that reopening created has been
    /// resolved by a press or release the feed saw since.
    /// A key pressed while the gate was closed — during
    /// the pause, or before `start` — and held into the
    /// reopened gate arrives first as auto-repeat, which
    /// neither set above can tell from a fresh press: it
    /// was never seen down. Its first press since the
    /// reopen is therefore unmarked, like an uncertain
    /// key's; a release seen since the reopen resolves
    /// the key, so the press after it is fresh again.
    /// Closing the gate clears both: events draining
    /// after the close predate it, and the sets above
    /// already vouch for their origins.
    press_origin_gate_reopened: bool,
    press_origin_resolved_keys: Vec<i32>,
    /// Origin marks for recorded key presses, by row
    /// identity. Weak so trimmed or cleared rows drop out
    /// instead of pinning commands or aliasing a reused
    /// allocation; pruned at each trim.
    press_origins: Vec<(Weak<Mutex<dyn MacroCommand>>, PressOrigin)>,
    /// Carried sub-notch scroll remainders (vertical, horizontal)
    /// in macOS scroll lines, each in `-1..=1` — see
    /// [`Recorder::on_macos_scroll`]. Cleared at start, on pause
    /// and on `clear`, and whenever a scroll arrives while the
    /// mouse-recording filter is off, so a remainder never
    /// combines with an unrelated later gesture.
    macos_scroll_remainder: (i32, i32),
    /// Carried sub-notch wheel remainders (vertical, horizontal)
    /// as `(remainder, units_per_notch)` in raw platform units —
    /// see [`Recorder::on_mouse_wheel`]. Cleared wherever
    /// `macos_scroll_remainder` is, so a remainder never combines
    /// across a pause, clear, or filter-off gap.
    wheel_remainder: [(i32, i32); 2],
    commands_changed: Option<Box<dyn FnMut() + Send>>,
    /// Hook-time mirror of [`Recorder::accepts_events`] — `true` iff
    /// `recording && !paused`, re-synced by every flag mutation below.
    /// Platform backends share the `Arc` with their OS hook procs
    /// (WH_KEYBOARD_LL/WH_MOUSE_LL) so input occurring during pause or
    /// after stop is never enqueued — the cross-platform design checks
    /// `_recording && !_paused` inside the proc; the specified behaviour
    /// uninstalls the hooks. A plain atomic load is safe to poll from a
    /// hook callback (no Mutex). The dispatch-time `accepts_events`
    /// gate stays authoritative for anything already enqueued.
    accepting: Arc<AtomicBool>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self::new()
    }
}

impl Recorder {
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
            mouse: RecordingMouse::new(),
            recording: false,
            paused: false,
            just_resumed: false,
            just_resumed_mouse: false,
            last_event_ms: 0,
            ready_floor_ms: i64::MIN,
            hook_epoch_floor_ms: i64::MIN,
            hook_finalized: true,
            filtered_keys_down: Vec::new(),
            filtered_buttons_down: Vec::new(),
            split_chord_modifiers: Vec::new(),
            pause_held_keys: Vec::new(),
            pause_held_buttons: Vec::new(),
            recorded_buttons_down: Vec::new(),
            drag_frame: None,
            drag_buttons: Vec::new(),
            last_primary_click: None,
            last_key_press_recorded: None,
            observed_keys_down: Vec::new(),
            uncertain_keys_down: Vec::new(),
            press_origin_gate_reopened: false,
            press_origin_resolved_keys: Vec::new(),
            press_origins: Vec::new(),
            macos_scroll_remainder: (0, 0),
            wheel_remainder: [(0, 0); 2],
            commands_changed: None,
            accepting: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Clone of the hook-time gate flag — `true` iff `recording &&
    /// !paused`. Hand to the platform input hook so its procs can drop
    /// gated events before they reach the channel (see the field docs).
    pub fn accepting_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.accepting)
    }

    /// Re-publish `recording && !paused` to the hook-time gate. Called
    /// at the end of every `recording`/`paused` mutation while the
    /// caller holds the recorder lock, so the flag can never observe a
    /// torn state relative to `accepts_events`.
    fn sync_accepting(&self) {
        self.accepting
            .store(self.recording && !self.paused, Ordering::Release);
    }

    /// Feed one physical key event into the origin tracking
    /// (see `observed_keys_down`), returning the press
    /// origin for a `KeyDown` the feed can vouch for.
    fn observe_key_event(&mut self, vk: i32, event: KeyboardEventType) -> Option<PressOrigin> {
        match event {
            KeyboardEventType::KeyDown => {
                if self.observed_keys_down.contains(&vk) {
                    Some(PressOrigin::Repeat)
                } else if self.uncertain_keys_down.contains(&vk) {
                    self.uncertain_keys_down.retain(|k| *k != vk);
                    self.resolve_press_origin_key(vk);
                    self.observed_keys_down.push(vk);
                    None
                } else if self.press_origin_gate_reopened
                    && !self.press_origin_resolved_keys.contains(&vk)
                {
                    // First press since the gate reopened:
                    // the key may have been pressed while
                    // the gate was closed and held into the
                    // reopen, making this auto-repeat the
                    // feed never saw begin (see
                    // `press_origin_gate_reopened`).
                    self.resolve_press_origin_key(vk);
                    self.observed_keys_down.push(vk);
                    None
                } else {
                    self.observed_keys_down.push(vk);
                    Some(PressOrigin::Fresh)
                }
            }
            KeyboardEventType::KeyUp => {
                self.observed_keys_down.retain(|k| *k != vk);
                self.uncertain_keys_down.retain(|k| *k != vk);
                // A release the feed saw since the reopen
                // resolves the key: the next press really
                // is fresh.
                self.resolve_press_origin_key(vk);
                None
            }
            KeyboardEventType::KeyPress => None,
        }
    }

    fn resolve_press_origin_key(&mut self, vk: i32) {
        if self.press_origin_gate_reopened && !self.press_origin_resolved_keys.contains(&vk) {
            self.press_origin_resolved_keys.push(vk);
        }
    }

    /// The gate is reopening (`start`, or `resume` from a
    /// pause): a key pressed while it was closed may
    /// arrive first as auto-repeat, so each key's first
    /// press is unmarked until a press or release the
    /// feed sees resolves it (see
    /// `press_origin_gate_reopened`).
    fn reopen_press_origin_gate(&mut self) {
        self.press_origin_gate_reopened = true;
        self.press_origin_resolved_keys.clear();
    }

    /// The gate is closing (pause/stop): keys down now may
    /// be released and re-pressed unseen, so their next
    /// press carries no origin mark. Events already queued
    /// ahead of the gate still drain through the feed
    /// afterwards and resolve the uncertainty in order — a
    /// drained release makes the next press fresh again,
    /// while a drained repeat press stays unmarked and
    /// trims with its hold as before.
    fn mark_observed_keys_uncertain(&mut self) {
        for vk in std::mem::take(&mut self.observed_keys_down) {
            if !self.uncertain_keys_down.contains(&vk) {
                self.uncertain_keys_down.push(vk);
            }
        }
        // Events draining after the close predate it; the
        // reopen uncertainty starts at the next reopen.
        self.press_origin_gate_reopened = false;
        self.press_origin_resolved_keys.clear();
    }

    /// Record a key command row, marking a press row with
    /// its origin for the pause/stop trim.
    fn add_key_command(&mut self, vk: i32, event: KeyboardEventType, origin: Option<PressOrigin>) {
        let cmd = shared(KeyboardCommand {
            key_code: vk,
            key_event_type: event,
        });
        if event == KeyboardEventType::KeyDown {
            if let Some(origin) = origin {
                self.press_origins.push((Arc::downgrade(&cmd), origin));
            }
        }
        self.add(cmd);
    }

    /// Recorded commands so far (live view for the UI's record preview).
    pub fn commands(&self) -> &[SharedCommand] {
        &self.commands
    }

    pub fn command_count(&self) -> usize {
        self.commands.len()
    }

    /// Gate shared by every platform hook — `if (!_recording || _paused) return`.
    fn accepts_events(&self) -> bool {
        self.recording && !self.paused
    }

    /// `AddDelay` — inserts `DELAY : <delta>` before the next event only when
    /// `delta > 1` ms. `event_ms` is the event's OWN tick when the feed came
    /// through the platform hook channel (`Some` — C# hook callbacks record
    /// synchronously on the hook thread, so the clock is sampled at event
    /// time); `None` samples `host.tick_count()` at dispatch like before.
    /// Always advances the clock; never fires `CommandsChanged`, exactly
    /// like the specified.
    ///
    /// Clock reads mirror the specified `SysHook_*Event` handlers, which call
    /// `TimeGetTime()` TWICE per recorded event (reference
    /// `RecordForm.SysHook_KeyboardEvent` rva=0x28930 / `SysHook_MouseEvent`
    /// rva=0x28a78): `num = TimeGetTime() - _timeHolder` uses the FIRST
    /// sample, then `_timeHolder` is re-armed with the SECOND sample.
    /// Storing the delta's own timestamp instead would measure the next
    /// delta from an earlier baseline and inflate every subsequent DELAY
    /// by the inter-sample gap (~1 tick). On the hook-channel feed the
    /// first sample is the proc's event-time stamp (`event_ms`) and the
    /// baseline anchors to it too: reading the second sample at
    /// dispatch instead would fold dispatcher lag (channel backlog,
    /// lock contention) into the baseline, making the next event's
    /// delta negative and dropping its DELAY — the in-proc second read
    /// it mirrors lagged the event by ~1 tick, not by the queue depth.
    /// `.max(now)` / `.max(last_event_ms)` keep the baseline monotonic
    /// and above `ready_floor_ms` even if a backend's clock reads
    /// backwards.
    fn add_delay(&mut self, host: &dyn PlatformHost, event_ms: Option<i64>) {
        // The ready floor only binds once the baseline has reached
        // it (empty list at ready: baseline == ready stamp). While
        // the baseline is still a pre-ready event, an event captured
        // before ready but delivered after it must keep its real
        // gap to that baseline — flooring it to the ready stamp
        // would inflate the DELAY by the remaining install latency.
        // The `.max(last_event_ms)` baseline below still prevents
        // any rewind.
        let now = event_ms
            .unwrap_or_else(|| host.tick_count())
            .max(self.ready_floor_ms.min(self.last_event_ms));
        // Saturating: a broken/mixed clock domain must not overflow-panic
        // (debug) or wrap to a small/negative delta (release).
        let delta = now.saturating_sub(self.last_event_ms);
        self.last_event_ms = match event_ms {
            Some(_) => now.max(self.last_event_ms),
            None => host.tick_count().max(now),
        };
        if delta > 1 {
            // One DELAY field is i32 milliseconds (~24.8 days). Clamping
            // a longer gap (recording left idle, or the machine asleep
            // on a tick clock that counts suspend time) to a single
            // i32::MAX silently shortened playback by the remainder;
            // consecutive DELAY lines parse and play back as their sum,
            // so split instead. The chunk cap (~680 years of gap) only
            // bounds the damage from a wildly wrong clock reading —
            // without it an absurd delta would allocate billions of
            // commands here.
            const MAX_DELAY_CHUNKS: i64 = 10_000;
            let mut remaining = delta.min(i32::MAX as i64 * MAX_DELAY_CHUNKS);
            while remaining > 0 {
                let chunk = remaining.min(i32::MAX as i64);
                self.commands.push(shared(DelayCommand {
                    pause_in_milliseconds: chunk as i32,
                    randomize: false,
                    randomize_milliseconds: 0,
                }));
                remaining -= chunk;
            }
        }
    }

    /// `Add` — appends the command and fires `CommandsChanged`.
    fn add(&mut self, cmd: SharedCommand) {
        self.commands.push(cmd);
        if let Some(cb) = &mut self.commands_changed {
            cb();
        }
    }

    /// Keyboard branch of `WinInputHook.KbdProc` / `MacInputRecorder.OnEvent`.
    /// `vk` is a Windows VK code (platform backends map native codes first).
    /// `KeyPress` is never recorded; `KeyUp` right after start/resume is
    /// suppressed when the list is empty or `just_resumed` is set.
    pub fn on_key_event(
        &mut self,
        vk: i32,
        event: KeyboardEventType,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_key_event_inner(vk, event, false, false, None, host, settings);
    }

    /// Hook-channel feed — see [`Recorder::on_mouse_move_at`] for the
    /// `event_ms`/gate contract. Windows `WH_KEYBOARD_LL` path.
    pub fn on_key_event_at(
        &mut self,
        vk: i32,
        event: KeyboardEventType,
        event_ms: i64,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_key_event_inner(vk, event, false, false, Some(event_ms), host, settings);
    }

    /// `SysHook_KeyboardEvent` keyEventCode 260/261 path — C# only applies
    /// the empty-list/`justResumed` skip to WM_KEYUP (257); a WM_SYSKEYUP
    /// is always recorded.
    pub fn on_sys_key_event(
        &mut self,
        vk: i32,
        event: KeyboardEventType,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_key_event_inner(vk, event, true, false, None, host, settings);
    }

    /// Hook-channel feed for the `WM_SYSKEY*` path — see
    /// [`Recorder::on_key_event_at`].
    pub fn on_sys_key_event_at(
        &mut self,
        vk: i32,
        event: KeyboardEventType,
        event_ms: i64,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_key_event_inner(vk, event, true, false, Some(event_ms), host, settings);
    }

    /// macOS `MacInputRecorder.OnEvent` path — unlike the Windows SysHook
    /// glue, C# clears `_justResumed` even when the keyup is SKIPPED
    /// (`if (_justResumed || _commands.Count == 0) { _justResumed =
    /// false; return; }`), so only the first keyup after resume drops.
    pub fn on_key_event_macos(
        &mut self,
        vk: i32,
        event: KeyboardEventType,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_key_event_inner(vk, event, false, true, None, host, settings);
    }

    /// Dispatch-time gate for DIRECT feeds (manual/UI). `hook_ms` marks a
    /// platform-hook-channel feed: the proc-side `accepting` flag already
    /// filtered at enqueue time, so the `accepts_events` re-check is
    /// skipped — C# hook callbacks record synchronously on the hook
    /// thread, meaning an enqueued event always predates the pause/stop
    /// mark; re-checking here would race the mark and drop the very tail
    /// event `RemoveLastKeyEvent`/`RemoveLastMouseClicks` must trim.
    fn accepts_direct_feed(&self, hook_ms: Option<i64>) -> bool {
        match hook_ms {
            // Epoch guard: see `hook_epoch_floor_ms`. Stamps are
            // taken after the proc-side gate opens (start/resume
            // publish the gate last), so a live-segment event never
            // stamps before its segment floor.
            Some(ms) => !self.hook_finalized && ms >= self.hook_epoch_floor_ms,
            None => self.accepts_events(),
        }
    }

    /// macOS unmapped-keycode path — `MacInputRecorder.OnEvent` clears
    /// `_justResumed` for keyDown/flagsChanged BEFORE `RecordKey`/
    /// `RecordModifier` early-return on `vk == 0`, and clears it inside
    /// the keyUp skip arm. No command and no delay is recorded (the
    /// `AddDelay` sits after the `vk == 0` return) — this call ONLY does
    /// the `just_resumed` bookkeeping behind the same gates as `OnEvent`.
    /// `key_up` selects the case-11 semantics: clear only when
    /// `just_resumed` is set or the command list is empty; `false`
    /// covers keyDown and flagsChanged, whose clear is unconditional.
    pub fn on_macos_unmapped_key(
        &mut self,
        key_up: bool,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        let _ = host;
        if !self.accepts_events() || !settings.enable_keyboard_recording {
            return;
        }
        if key_up {
            if self.just_resumed || self.commands.is_empty() {
                self.just_resumed = false;
            }
        } else {
            self.just_resumed = false;
        }
    }

    /// macOS `flagsChanged` path — `OnEvent` case 12 clears
    /// `_justResumed` and calls `RecordModifier` UNCONDITIONALLY: a
    /// modifier press/release is always recorded, even as the first
    /// event after start/resume or while the list is still empty (no
    /// keyup suppression — that check only wraps the key-event arms).
    pub fn on_macos_modifier_event(
        &mut self,
        vk: i32,
        down: bool,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        if !self.accepts_events() {
            return;
        }
        let origin = self.observe_key_event(
            vk,
            if down {
                KeyboardEventType::KeyDown
            } else {
                KeyboardEventType::KeyUp
            },
        );
        if !down {
            // Held through the pause and released now: the
            // release pairs through the normal paths below, so
            // the pause-held mark is resolved with no
            // synthesized release.
            self.take_pause_held_key(vk);
        }
        if !down && self.drop_split_modifier_release(vk) {
            // Split chord: the partner was filtered out, so the
            // recorded modifier down was removed with this
            // release instead of leaving a bare modifier tap.
            return;
        }
        if !settings.enable_keyboard_recording {
            // Filter toggled off mid-hold: track the filtered press,
            // but a release pairing a recorded press still records
            // (see `filtered_keys_down`).
            if down {
                if self.take_pause_held_key(vk) && self.has_unmatched_key_down(vk) {
                    // First press after resume of a modifier held
                    // across the pause (see `pause_held_keys`):
                    // synthesize the possibly-missing release
                    // even though this press is filtered out,
                    // like a pairing release.
                    self.add_delay(host, None);
                    self.add(shared(KeyboardCommand {
                        key_code: vk,
                        key_event_type: KeyboardEventType::KeyUp,
                    }));
                }
                // Filtered press: a later trim must not remove an
                // earlier genuine key event in its place.
                self.last_key_press_recorded = Some(false);
                if !self.filtered_keys_down.contains(&vk) {
                    self.filtered_keys_down.push(vk);
                }
                if !self.has_unmatched_key_down(vk) {
                    // A fresh filtered modifier is a filtered
                    // chord partner for any recorded modifier
                    // still held; auto-repeat of a recorded
                    // modifier is not.
                    self.mark_split_chord_modifiers();
                }
                return;
            }
            self.filtered_keys_down.retain(|k| *k != vk);
            if !self.has_unmatched_key_down(vk) {
                return;
            }
        } else if down {
            self.last_key_press_recorded = Some(true);
            self.filtered_keys_down.retain(|k| *k != vk);
            if !self.has_unmatched_key_down(vk) {
                // Fresh press, not auto-repeat of a held split
                // chord: any stale split mark belongs to an
                // earlier hold whose down is already gone.
                self.split_chord_modifiers.retain(|k| *k != vk);
            }
        } else if self.filtered_keys_down.contains(&vk) && !self.has_unmatched_key_down(vk) {
            // Press was filtered out; this release has no recorded
            // press to pair with.
            self.filtered_keys_down.retain(|k| *k != vk);
            return;
        }
        self.just_resumed = false;
        // First press after resume of a modifier held across
        // the pause (see `pause_held_keys`): synthesize the
        // possibly-missing release ahead of this press, with no
        // delay between them. The unmatched check guards a down
        // trimmed or cleared after the resume.
        let synthesize_release =
            down && self.take_pause_held_key(vk) && self.has_unmatched_key_down(vk);
        self.add_delay(host, None);
        if synthesize_release {
            self.add(shared(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            }));
        }
        if down && !self.has_unmatched_key_down(vk) {
            // A fresh recorded modifier is a recorded chord
            // partner: restore any modifier downs the filter
            // dropped before it, and a split chord it joins
            // stands with this partner.
            self.synthesize_filtered_modifiers(Some(vk));
            self.split_chord_modifiers.clear();
        }
        self.add_key_command(
            vk,
            if down {
                KeyboardEventType::KeyDown
            } else {
                KeyboardEventType::KeyUp
            },
            origin,
        );
    }

    /// Whether the latest recorded event for `vk` is a KeyDown — i.e.
    /// the key was pressed during recording and not yet released in
    /// the recorded list. Scans the list itself (not a side set) so
    /// trims and `clear()` are automatically reflected.
    fn has_unmatched_key_down(&self, vk: i32) -> bool {
        matches!(
            self.commands
                .iter()
                .rev()
                .filter_map(keyboard_info)
                .find(|(code, _)| *code == vk),
            Some((_, KeyboardEventType::KeyDown))
        )
    }

    /// Consume `vk`'s pause-held mark (see `pause_held_keys`),
    /// reporting whether it was marked. The first press or
    /// release of the key after resume resolves the mark either
    /// way, so it is taken exactly once.
    fn take_pause_held_key(&mut self, vk: i32) -> bool {
        let marked = self.pause_held_keys.contains(&vk);
        if marked {
            self.pause_held_keys.retain(|k| *k != vk);
        }
        marked
    }

    /// (Re)mark every key whose recorded down is still
    /// unmatched (latest recorded event for the key is a down),
    /// most recent down first — see `pause_held_keys`. Called
    /// at `pause` (so stopping while still paused can pair a
    /// holder released during the pause) and again at `resume`
    /// after the split-chord cleanup and any pause trim, so
    /// only downs still in the list are marked then.
    fn mark_pause_held_keys(&mut self) {
        self.pause_held_keys.clear();
        let mut seen: Vec<i32> = Vec::new();
        for cmd in self.commands.iter().rev() {
            if let Some((code, event)) = keyboard_info(cmd) {
                if !seen.contains(&code) {
                    seen.push(code);
                    if event == KeyboardEventType::KeyDown {
                        self.pause_held_keys.push(code);
                    }
                }
            }
        }
    }

    /// (Re)mark every button whose recorded press is still
    /// unmatched (latest recorded L/R/M event for the button is
    /// a down), most recent press first — see
    /// `pause_held_buttons`. The stored codes in the list
    /// already carry the side pinned at the press, so the mark
    /// is simply the matching stored release code. Called at
    /// `pause` and again at `resume`, like
    /// [`Recorder::mark_pause_held_keys`].
    fn mark_pause_held_buttons(&mut self) {
        self.pause_held_buttons.clear();
        let mut seen: Vec<MouseEventCodes> = Vec::new();
        for cmd in self.commands.iter().rev() {
            let code = cmd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mouse_event_code();
            let (stored_up, is_down) = match code {
                Some(MouseEventCodes::LeftButtonDown) => (MouseEventCodes::LeftButtonUp, true),
                Some(MouseEventCodes::LeftButtonUp) => (MouseEventCodes::LeftButtonUp, false),
                Some(MouseEventCodes::RightButtonDown) => (MouseEventCodes::RightButtonUp, true),
                Some(MouseEventCodes::RightButtonUp) => (MouseEventCodes::RightButtonUp, false),
                Some(MouseEventCodes::MiddleButtonDown) => (MouseEventCodes::MiddleButtonUp, true),
                Some(MouseEventCodes::MiddleButtonUp) => (MouseEventCodes::MiddleButtonUp, false),
                _ => continue,
            };
            if !seen.contains(&stored_up) {
                seen.push(stored_up);
                if is_down {
                    self.pause_held_buttons.push(stored_up);
                }
            }
        }
    }

    /// Chord modifiers: sided Shift/Ctrl/Alt (VK 160-165) plus
    /// Win/Command (VK 91/92) and the generic Shift/Ctrl/Alt
    /// (VK 16/17/18). Wider than the sided
    /// `MODIFIER_VK_MIN..=MODIFIER_VK_MAX` range on purpose —
    /// a bare Win/Command tap left by a split chord is just as
    /// wrong at playback as a bare Alt tap, and the pause/stop
    /// trimmer uses this same set so a synthetic generic
    /// trigger chord trims whole. Physical capture
    /// always maps to the sided VKs, but the Windows hook
    /// forwards VKs verbatim with injected events included, and
    /// playback sends VK 17/18 verbatim (only 16 is remapped),
    /// so a macro holding `ControlKey`/`Menu` played back
    /// mid-recording — or any app injecting a generic modifier
    /// — really does feed 16/17/18 in here.
    fn is_modifier_vk(vk: i32) -> bool {
        matches!(vk, 16 | 17 | 18 | 91 | 92) || (MODIFIER_VK_MIN..=MODIFIER_VK_MAX).contains(&vk)
    }

    /// A chord partner press was just dropped by a recording
    /// filter: every modifier whose recorded down is still
    /// unmatched is now heading for a bare modifier tap unless a
    /// later partner records (see `split_chord_modifiers`).
    fn mark_split_chord_modifiers(&mut self) {
        // One reverse pass: the latest recorded event per
        // modifier decides whether its down is still unmatched.
        // Slots: VK 16, 17, 18, 91, 92, then 160-165.
        let mut seen = [false; 11];
        let mut held = Vec::new();
        for cmd in self.commands.iter().rev() {
            if let Some((code, event)) = keyboard_info(cmd) {
                if Self::is_modifier_vk(code) {
                    let slot_index = match code {
                        16 => 0,
                        17 => 1,
                        18 => 2,
                        91 => 3,
                        92 => 4,
                        _ => (code - MODIFIER_VK_MIN + 5) as usize,
                    };
                    let slot = &mut seen[slot_index];
                    if !*slot {
                        *slot = true;
                        if event == KeyboardEventType::KeyDown {
                            held.push(code);
                        }
                    }
                }
            }
            if seen.iter().all(|s| *s) {
                break;
            }
        }
        for vk in held {
            if !self.split_chord_modifiers.contains(&vk) {
                self.split_chord_modifiers.push(vk);
            }
        }
    }

    /// Indices of `vk`'s unmatched recorded KeyDowns (auto-repeat
    /// can record several) and whether a chord partner was
    /// recorded after the first of them — a non-modifier key
    /// press, a mouse button press or a wheel tick. Modifier
    /// events, key/button releases and mouse moves do not count:
    /// they do not give the modifier a chord to belong to.
    fn split_modifier_downs(&self, vk: i32) -> Option<(Vec<usize>, bool)> {
        // The unmatched segment starts after the latest recorded
        // release of this modifier.
        let segment_start = self
            .commands
            .iter()
            .rposition(|cmd| keyboard_info(cmd) == Some((vk, KeyboardEventType::KeyUp)))
            .map_or(0, |index| index + 1);
        let downs: Vec<usize> = self.commands[segment_start..]
            .iter()
            .enumerate()
            .filter(|(_, cmd)| keyboard_info(cmd) == Some((vk, KeyboardEventType::KeyDown)))
            .map(|(index, _)| segment_start + index)
            .collect();
        let first_down = *downs.first()?;
        let partner = self.commands[first_down + 1..].iter().any(|cmd| {
            if let Some((code, event)) = keyboard_info(cmd) {
                event == KeyboardEventType::KeyDown && !Self::is_modifier_vk(code)
            } else {
                matches!(
                    cmd.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .mouse_event_code(),
                    Some(
                        MouseEventCodes::LeftButtonDown
                            | MouseEventCodes::RightButtonDown
                            | MouseEventCodes::MiddleButtonDown
                            | MouseEventCodes::Wheel
                            | MouseEventCodes::HorizontalWheel
                            | MouseEventCodes::Other(515 | 518 | 521 | 523 | 525)
                    )
                )
            }
        });
        Some((downs, partner))
    }

    /// Modifier release for a split chord (see
    /// `split_chord_modifiers`): when no partner was recorded,
    /// remove the recorded down and report `true` so the caller
    /// drops the release too — nothing of the chord remains.
    /// With a recorded partner, report `false` and let the
    /// normal pairing paths record the release. With no
    /// unmatched down left (a trim or the resume cleanup took
    /// it), the release has nothing to pair with: report `true`
    /// so it drops instead of recording as an orphan up. A fresh
    /// press clears the mark before recording, so a genuine tap
    /// after the cleanup is unaffected.
    fn drop_split_modifier_release(&mut self, vk: i32) -> bool {
        if !self.split_chord_modifiers.contains(&vk) {
            return false;
        }
        self.split_chord_modifiers.retain(|k| *k != vk);
        // A filtered auto-repeat may have parked the modifier in
        // `filtered_keys_down`; it is physically released now, so
        // a later partner must not synthesize a down for it.
        self.filtered_keys_down.retain(|k| *k != vk);
        match self.split_modifier_downs(vk) {
            Some((indices, false)) => {
                for index in indices.into_iter().rev() {
                    self.commands.remove(index);
                }
                // The modifier press is no longer in the list, so
                // a later trim must not treat it as a recorded
                // trigger press and eat an earlier genuine event.
                self.last_key_press_recorded = Some(false);
                true
            }
            Some((_, true)) => false,
            None => true,
        }
    }

    /// A chord partner is about to record while modifier presses
    /// were filtered out: emit those modifier downs first, in
    /// press order, so the partner does not play back without
    /// its modifier. The synthesized downs pair with the real
    /// releases through the normal unmatched-down paths, so the
    /// modifiers leave `filtered_keys_down` here. Callers invoke
    /// this after `add_delay`, immediately before adding the
    /// partner command. `except` is the partner itself when it
    /// is a modifier: its own filtered press must not synthesize
    /// a second down ahead of the recorded one.
    fn synthesize_filtered_modifiers(&mut self, except: Option<i32>) {
        let mut synthesized = false;
        let mut index = 0;
        while index < self.filtered_keys_down.len() {
            let vk = self.filtered_keys_down[index];
            if Some(vk) != except && Self::is_modifier_vk(vk) && !self.has_unmatched_key_down(vk) {
                self.filtered_keys_down.remove(index);
                self.add(shared(KeyboardCommand {
                    key_code: vk,
                    key_event_type: KeyboardEventType::KeyDown,
                }));
                synthesized = true;
            } else {
                index += 1;
            }
        }
        if synthesized {
            // The modifier press is in the list now; a later trim
            // may treat it as recorded, like a press that was
            // never filtered.
            self.last_key_press_recorded = Some(true);
        }
    }

    fn on_key_event_inner(
        &mut self,
        vk: i32,
        event: KeyboardEventType,
        is_sys: bool,
        clear_just_resumed_on_skip: bool,
        hook_ms: Option<i64>,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        if !self.accepts_direct_feed(hook_ms) {
            return;
        }
        if event == KeyboardEventType::KeyPress {
            return;
        }
        let origin = self.observe_key_event(vk, event);
        if event == KeyboardEventType::KeyUp {
            // Held through the pause and released now: the
            // release pairs with the recorded down through the
            // normal paths below (or is dropped with a split
            // chord), so the pause-held mark (see
            // `pause_held_keys`) is resolved with no synthesized
            // release.
            self.take_pause_held_key(vk);
        }
        if event == KeyboardEventType::KeyUp
            && Self::is_modifier_vk(vk)
            && self.drop_split_modifier_release(vk)
        {
            // Split chord: the partner was filtered out, so the
            // recorded modifier down was removed with this
            // release instead of leaving a bare modifier tap.
            // The keyup suppression is not consumed, like a held
            // release pairing across a pause.
            return;
        }
        if !settings.enable_keyboard_recording {
            // Filter toggled off mid-hold (see `filtered_keys_down`):
            // track filtered presses, drop their releases, but still
            // record a release that pairs a recorded press — the
            // filter must not leave the key down at playback.
            match event {
                KeyboardEventType::KeyDown => {
                    if self.take_pause_held_key(vk) && self.has_unmatched_key_down(vk) {
                        // First press after resume of a key held
                        // across the pause (see `pause_held_keys`):
                        // synthesize the possibly-missing release
                        // even though this press is filtered out,
                        // like a pairing release, or the recorded
                        // down stays unmatched at playback.
                        self.add_delay(host, hook_ms);
                        self.add(shared(KeyboardCommand {
                            key_code: vk,
                            key_event_type: KeyboardEventType::KeyUp,
                        }));
                    }
                    // Filtered press: a later trim must not remove
                    // an earlier genuine key event in its place.
                    self.last_key_press_recorded = Some(false);
                    if !self.filtered_keys_down.contains(&vk) {
                        self.filtered_keys_down.push(vk);
                    }
                    if !Self::is_modifier_vk(vk) || !self.has_unmatched_key_down(vk) {
                        // A filtered chord partner — a main key,
                        // or a fresh modifier joining recorded
                        // modifiers still held (auto-repeat of a
                        // recorded modifier is not a partner):
                        // the held modifiers must not remain as
                        // bare taps when they are released.
                        self.mark_split_chord_modifiers();
                    }
                    return;
                }
                KeyboardEventType::KeyUp => {
                    self.filtered_keys_down.retain(|k| *k != vk);
                    if !self.has_unmatched_key_down(vk) {
                        return;
                    }
                    self.add_delay(host, hook_ms);
                    self.add(shared(KeyboardCommand {
                        key_code: vk,
                        key_event_type: event,
                    }));
                    return;
                }
                KeyboardEventType::KeyPress => return,
            }
        }
        match event {
            KeyboardEventType::KeyDown => {
                self.last_key_press_recorded = Some(true);
                self.filtered_keys_down.retain(|k| *k != vk);
                if Self::is_modifier_vk(vk) && !self.has_unmatched_key_down(vk) {
                    // Fresh press, not auto-repeat of a held split
                    // chord: any stale split mark belongs to an
                    // earlier hold whose down is already gone.
                    self.split_chord_modifiers.retain(|k| *k != vk);
                }
            }
            KeyboardEventType::KeyUp
                if self.filtered_keys_down.contains(&vk) && !self.has_unmatched_key_down(vk) =>
            {
                // Press was filtered out while recording was off;
                // the release has no recorded press to pair with.
                self.filtered_keys_down.retain(|k| *k != vk);
                return;
            }
            _ => {}
        }
        // Specified: skip keyup when the command list is empty or just
        // resumed — and `_justResumed` is only cleared inside the add
        // block, so a skipped keyup leaves it set (every keyup is dropped
        // until the next keydown/accepted event). The skip is gated on
        // `keyEventCode == 257`, so syskey-ups bypass it.
        //
        // One exception: a key whose KeyDown was recorded before the
        // pause and is still held (its latest recorded event is that
        // KeyDown — auto-repeat KeyDowns included). Dropping its
        // release would leave the key — typically a modifier — down
        // for every later command at playback. The resume chord is
        // unaffected: its KeyDown happened while paused, so it has no
        // unmatched recorded KeyDown and its KeyUp still drops. The
        // held release also must not consume the suppression, or the
        // resume chord's KeyUp (released after it) would record as an
        // orphan.
        let held_release = event == KeyboardEventType::KeyUp
            && !is_sys
            && self.just_resumed
            && self.has_unmatched_key_down(vk);
        if event == KeyboardEventType::KeyUp
            && !is_sys
            && !held_release
            && (self.just_resumed || self.commands.is_empty())
        {
            if clear_just_resumed_on_skip {
                self.just_resumed = false;
            }
            return;
        }
        if !held_release {
            self.just_resumed = false;
        }
        // First press after resume of a key held across the
        // pause (see `pause_held_keys`): synthesize
        // the possibly-missing release ahead of this press, with
        // no delay between them, before any filtered modifier
        // downs this press restores. The unmatched check guards
        // a down trimmed or cleared after the resume.
        let synthesize_release = event == KeyboardEventType::KeyDown
            && self.take_pause_held_key(vk)
            && self.has_unmatched_key_down(vk);
        self.add_delay(host, hook_ms);
        if synthesize_release {
            self.add(shared(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            }));
        }
        if event == KeyboardEventType::KeyDown && !Self::is_modifier_vk(vk) {
            // Recorded chord partner: restore any modifier downs
            // the filter dropped before it.
            self.synthesize_filtered_modifiers(None);
        } else if event == KeyboardEventType::KeyDown && !self.has_unmatched_key_down(vk) {
            // A fresh recorded modifier is a recorded chord
            // partner too: restore the modifier downs the filter
            // dropped before it, and a split chord it joins
            // stands with this partner. Auto-repeat of a held
            // modifier is not a partner.
            self.synthesize_filtered_modifiers(Some(vk));
            self.split_chord_modifiers.clear();
        }
        self.add_key_command(vk, event, origin);
    }

    /// Create a mouse command in the pinned drag frame (if a
    /// drag is in progress), refreshing the frame's relative
    /// fallback origin from the foreground rect just seen.
    /// Returns the frame actually used, for pinning at a press.
    fn create_mouse(
        &mut self,
        x: i32,
        y: i32,
        code: MouseEventCodes,
        wheel_delta: i32,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) -> (MouseCommand, DragFrame) {
        let (cmd, used) =
            self.mouse
                .create_in_frame(x, y, code, wheel_delta, host, settings, self.drag_frame);
        if self.drag_frame.is_some() && used.mode == CoordinatesMode::RelativeToForegroundWnd {
            self.drag_frame = Some(used);
        }
        (cmd, used)
    }

    /// Mouse move — recorded only when `Settings.RecordMouseMoves` (the specified
    /// checks this per hook message, so moves are opt-in while clicks are not).
    pub fn on_mouse_move(&mut self, x: i32, y: i32, host: &dyn PlatformHost, settings: &Settings) {
        self.on_mouse_move_inner(x, y, None, host, settings);
    }

    /// Hook-channel feed — see [`Recorder::on_key_event_at`] for the
    /// `event_ms`/gate contract. `event_ms` is the LL-hook proc's tick
    /// (`GetTickCount64` domain, same clock as `host.tick_count()`).
    pub fn on_mouse_move_at(
        &mut self,
        x: i32,
        y: i32,
        event_ms: i64,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_mouse_move_inner(x, y, Some(event_ms), host, settings);
    }

    fn on_mouse_move_inner(
        &mut self,
        x: i32,
        y: i32,
        hook_ms: Option<i64>,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        if !self.accepts_direct_feed(hook_ms)
            || !settings.enable_mouse_recording
            || !settings.record_mouse_moves
        {
            return;
        }
        self.add_delay(host, hook_ms);
        let (cmd, _) = self.create_mouse(x, y, MouseEventCodes::Move, 0, host, settings);
        self.add(shared(cmd));
    }

    /// Mouse button down/up. `code` is the RAW unswapped code
    /// (`LeftButtonDown`, `RightButtonUp`, `MiddleButtonDown`, ...);
    /// [`RecordingMouse::create`] applies the L/R swap.
    pub fn on_mouse_button(
        &mut self,
        x: i32,
        y: i32,
        code: MouseEventCodes,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_mouse_button_inner(x, y, code, None, host, settings);
    }

    /// Hook-channel feed — see [`Recorder::on_key_event_at`].
    pub fn on_mouse_button_at(
        &mut self,
        x: i32,
        y: i32,
        code: MouseEventCodes,
        event_ms: i64,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_mouse_button_inner(x, y, code, Some(event_ms), host, settings);
    }

    /// Whether the latest recorded event for this button is its
    /// press — i.e. the button was pressed during recording and not
    /// yet released in the recorded list. `stored_up` is the release
    /// code as [`RecordingMouse::create`] would store it (L/R swap
    /// already applied), matching the codes in the list. Scans the
    /// list itself so trims and `clear()` are reflected, like
    /// [`Recorder::has_unmatched_key_down`].
    fn has_unmatched_button_down(&self, stored_up: MouseEventCodes) -> bool {
        // Side buttons record as the raw codes 523 (press) / 524
        // (release), and a double-click press can arrive as 525 —
        // both press forms pair with a 524 release.
        let is_down = |c: MouseEventCodes| match stored_up {
            MouseEventCodes::LeftButtonUp => c == MouseEventCodes::LeftButtonDown,
            MouseEventCodes::RightButtonUp => c == MouseEventCodes::RightButtonDown,
            MouseEventCodes::MiddleButtonUp => c == MouseEventCodes::MiddleButtonDown,
            MouseEventCodes::Other(524) => {
                c == MouseEventCodes::Other(523) || c == MouseEventCodes::Other(525)
            }
            _ => false,
        };
        if !matches!(
            stored_up,
            MouseEventCodes::LeftButtonUp
                | MouseEventCodes::RightButtonUp
                | MouseEventCodes::MiddleButtonUp
                | MouseEventCodes::Other(524)
        ) {
            return false;
        }
        matches!(
            self.commands
                .iter()
                .rev()
                .filter_map(|c| {
                    c.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .mouse_event_code()
                })
                .find(|c| is_down(*c) || *c == stored_up),
            Some(c) if is_down(c)
        )
    }

    fn on_mouse_button_inner(
        &mut self,
        x: i32,
        y: i32,
        code: MouseEventCodes,
        hook_ms: Option<i64>,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        if !self.accepts_direct_feed(hook_ms) {
            return;
        }
        // Filter toggled mid-hold (see `filtered_buttons_down`):
        // track presses filtered out while mouse recording was off
        // so their release drops instead of recording as an orphan
        // button-up, and still record a release that pairs a
        // recorded press after the filter turns off, or playback
        // keeps dragging with the button down.
        // Double-click press forms (raw 515/518/521, like the
        // side-button 525) fold to their button's press code for
        // pairing: the release that follows pairs with them.
        let press_code = match code {
            MouseEventCodes::LeftButtonDown
            | MouseEventCodes::RightButtonDown
            | MouseEventCodes::MiddleButtonDown
            | MouseEventCodes::Other(523) => Some(code),
            MouseEventCodes::Other(515) => Some(MouseEventCodes::LeftButtonDown),
            MouseEventCodes::Other(518) => Some(MouseEventCodes::RightButtonDown),
            MouseEventCodes::Other(521) => Some(MouseEventCodes::MiddleButtonDown),
            MouseEventCodes::Other(525) => Some(MouseEventCodes::Other(523)),
            _ => None,
        };
        let release_press_code = match code {
            MouseEventCodes::LeftButtonUp => Some(MouseEventCodes::LeftButtonDown),
            MouseEventCodes::RightButtonUp => Some(MouseEventCodes::RightButtonDown),
            MouseEventCodes::MiddleButtonUp => Some(MouseEventCodes::MiddleButtonDown),
            MouseEventCodes::Other(524) => Some(MouseEventCodes::Other(523)),
            _ => None,
        };
        // Effective L/R swap for THIS event, and the release side
        // pinned when the matching press was recorded (see
        // `recorded_buttons_down`). Every pairing decision below
        // and the stored release code use the pinned side when
        // there is one; the live swap only decides presses and
        // releases with no recorded press to pair with.
        let swapped = host.mouse_buttons_swapped() || settings.invert_mouse_buttons;
        let pinned_up = release_press_code.and_then(|press| {
            self.recorded_buttons_down
                .iter()
                .find(|(p, _)| *p == press)
                .map(|(_, up)| *up)
        });
        let stored_up = pinned_up.unwrap_or(if swapped {
            swap_mouse_buttons(code)
        } else {
            code
        });
        // The first press or release of a pause-held button
        // after resume resolves its mark either way (see
        // `pause_held_buttons`): a release pairs normally, a
        // re-press synthesizes the missing release below, and
        // the new hold must not gain a second synthesized
        // release at `stop`. The stored side that counts is
        // the pinned one when there is a recorded press, else
        // the side this event itself is stored as. Filtered
        // events resolve the mark too, like the pairing
        // synthesis below.
        let mark_up = if release_press_code.is_some() {
            Some(stored_up)
        } else {
            match press_code {
                Some(
                    press @ (MouseEventCodes::LeftButtonDown
                    | MouseEventCodes::RightButtonDown
                    | MouseEventCodes::MiddleButtonDown),
                ) => Some(
                    self.recorded_buttons_down
                        .iter()
                        .find(|(p, _)| *p == press)
                        .map(|(_, up)| *up)
                        .unwrap_or_else(|| {
                            let raw_up = match press {
                                MouseEventCodes::LeftButtonDown => MouseEventCodes::LeftButtonUp,
                                MouseEventCodes::RightButtonDown => MouseEventCodes::RightButtonUp,
                                _ => MouseEventCodes::MiddleButtonUp,
                            };
                            if swapped {
                                swap_mouse_buttons(raw_up)
                            } else {
                                raw_up
                            }
                        }),
                ),
                _ => None,
            }
        };
        if let Some(up) = mark_up {
            self.pause_held_buttons.retain(|b| *b != up);
        }
        // A fresh press of a button whose recorded press is
        // still unmatched proves its release happened
        // unrecorded — released during a pause (gate dropped
        // it) or trimmed away: a held button cannot be pressed
        // again. Synthesize the missing release, on the side
        // pinned at the recorded press, before this press, or
        // the unmatched down turns the new click into a drag
        // from the holder point. Like a pairing release, it
        // records even when this press itself is filtered out.
        if let Some(press) = press_code {
            let pinned = self
                .recorded_buttons_down
                .iter()
                .find(|(p, _)| *p == press)
                .map(|(_, up)| *up);
            if let Some(pinned_up) = pinned {
                if self.has_unmatched_button_down(pinned_up) {
                    self.add_delay(host, hook_ms);
                    let (mut cmd, _) = self.create_mouse(x, y, pinned_up, 0, host, settings);
                    cmd.mouse_event_code = pinned_up;
                    self.recorded_buttons_down.retain(|(p, _)| *p != press);
                    // The synthesized release closes the old drag:
                    // the re-press below chooses a fresh frame.
                    self.drag_buttons.retain(|b| *b != press);
                    if self.drag_buttons.is_empty() {
                        self.drag_frame = None;
                    }
                    self.add(shared(cmd));
                }
            }
        }
        if !settings.enable_mouse_recording {
            if let Some(press) = press_code {
                if press == MouseEventCodes::LeftButtonDown {
                    // This primary press is not recorded, so a
                    // later trim must not remove an earlier
                    // genuine click in its place.
                    self.last_primary_click = Some(LastPrimaryClick::Filtered);
                }
                if !self.filtered_buttons_down.contains(&press) {
                    self.filtered_buttons_down.push(press);
                }
                // A filtered chord partner: recorded modifiers
                // still held must not remain as bare taps when
                // they are released.
                self.mark_split_chord_modifiers();
                return;
            }
            if let Some(press) = release_press_code {
                self.filtered_buttons_down.retain(|c| *c != press);
                if !self.has_unmatched_button_down(stored_up) {
                    self.recorded_buttons_down.retain(|(p, _)| *p != press);
                    return;
                }
                // Pairing release: record despite the filter.
            } else {
                return;
            }
        } else if let Some(press) = press_code {
            self.filtered_buttons_down.retain(|c| *c != press);
            if press == MouseEventCodes::LeftButtonDown {
                self.last_primary_click = Some(LastPrimaryClick::Recorded { swapped });
            }
            // Pin the stored release side for this press. The raw
            // release code mirrors the press button; the live swap
            // decides which side it is stored as.
            let raw_up = match press {
                MouseEventCodes::LeftButtonDown => MouseEventCodes::LeftButtonUp,
                MouseEventCodes::RightButtonDown => MouseEventCodes::RightButtonUp,
                MouseEventCodes::MiddleButtonDown => MouseEventCodes::MiddleButtonUp,
                _ => MouseEventCodes::Other(524),
            };
            let pinned = if swapped {
                swap_mouse_buttons(raw_up)
            } else {
                raw_up
            };
            match self
                .recorded_buttons_down
                .iter_mut()
                .find(|(p, _)| *p == press)
            {
                Some(slot) => slot.1 = pinned,
                None => self.recorded_buttons_down.push((press, pinned)),
            }
        } else if let Some(press) = release_press_code {
            if self.filtered_buttons_down.contains(&press)
                && (pinned_up.is_none() || !self.has_unmatched_button_down(stored_up))
            {
                // Press was filtered out and no recorded press of
                // this button is held: the release is an orphan
                // even if its live-swap side happens to match a
                // different button still held.
                self.filtered_buttons_down.retain(|c| *c != press);
                self.recorded_buttons_down.retain(|(p, _)| *p != press);
                return;
            }
        }
        // Mouse analogue of the keyup suppression in
        // `on_key_event_inner`: a button pressed before recording
        // started (or while paused) and released after start/resume
        // has no recorded press to pair with, and recording the
        // release alone fires a stray button-up at the release point
        // on playback. A button whose press was recorded before the
        // pause is still held — its release must record, or playback
        // keeps dragging with the button down. The dropped release
        // records no delay either, like a skipped keyup. Side-button
        // releases (raw code 524) get the same treatment: playback
        // of a lone 524 only repositions the cursor to the release
        // point, teleporting it mid-macro.
        if matches!(
            code,
            MouseEventCodes::LeftButtonUp
                | MouseEventCodes::RightButtonUp
                | MouseEventCodes::MiddleButtonUp
                | MouseEventCodes::Other(524)
        ) && (self.just_resumed_mouse || self.commands.is_empty())
        {
            if !self.has_unmatched_button_down(stored_up) {
                if let Some(press) = release_press_code {
                    self.recorded_buttons_down.retain(|(p, _)| *p != press);
                }
                return;
            }
        }
        if press_code.is_some() && settings.enable_mouse_recording {
            // A recorded press ends the start/resume window for
            // button releases (see `just_resumed_mouse`).
            self.just_resumed_mouse = false;
        }
        self.add_delay(host, hook_ms);
        if press_code.is_some() && settings.enable_mouse_recording {
            // Recorded chord partner: restore any modifier downs
            // the keyboard filter dropped before it.
            self.synthesize_filtered_modifiers(None);
        }
        let (mut cmd, used_frame) = self.create_mouse(x, y, code, 0, host, settings);
        if let Some(pinned) = pinned_up {
            // `create` applied the live swap; the release pairs
            // with the side pinned at the recorded press.
            cmd.mouse_event_code = pinned;
        }
        if let Some(press) = release_press_code {
            self.recorded_buttons_down.retain(|(p, _)| *p != press);
            // The release recorded in the pinned frame; the frame
            // resets once no recorded button is still held. An
            // orphan release (no held press of its own) leaves a
            // frame other held buttons still need.
            self.drag_buttons.retain(|b| *b != press);
            if self.drag_buttons.is_empty() {
                self.drag_frame = None;
            }
        }
        if let Some(press) = press_code {
            if settings.enable_mouse_recording {
                if !self.drag_buttons.contains(&press) {
                    self.drag_buttons.push(press);
                }
                // Pin the frame for the rest of the drag: the
                // frame this press recorded in, except in
                // offsets mode, where the chain's frame is the
                // delta frame even when this press was the
                // first-event fallthrough (no last point yet, so
                // it recorded absolute/relative) — pinning the
                // fallthrough mode would break the delta chain,
                // and toggling offsets off mid-drag must not
                // switch the release out of it either.
                if self.drag_frame.is_none() {
                    self.drag_frame = Some(if settings.record_mouse_offsets {
                        DragFrame {
                            mode: CoordinatesMode::RelativeToCurrentMousePosition,
                            fallback_origin: None,
                        }
                    } else {
                        used_frame
                    });
                }
            }
        }
        self.add(shared(cmd));
    }

    /// Mouse wheel / horizontal wheel. `SysHook_MouseEvent` adds the
    /// command unconditionally — even a zero `WheelDelta` is recorded.
    /// The stored `WheelDelta` is whole notches: a high-resolution
    /// wheel reports fractions of a notch per step (e.g. 60 of 120
    /// units), so the sub-notch remainder carries per axis into the
    /// next step instead of truncating every step to zero and
    /// losing the scroll. A step that completes no notch still
    /// records its zero-delta command, keeping the event timing.
    /// See [`WheelScroll`] for the platform split on coordinate
    /// recording.
    pub fn on_mouse_wheel(
        &mut self,
        x: i32,
        y: i32,
        scroll: WheelScroll,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_mouse_wheel_inner(x, y, scroll, None, host, settings);
    }

    /// Hook-channel feed — see [`Recorder::on_key_event_at`].
    pub fn on_mouse_wheel_at(
        &mut self,
        x: i32,
        y: i32,
        scroll: WheelScroll,
        event_ms: i64,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        self.on_mouse_wheel_inner(x, y, scroll, Some(event_ms), host, settings);
    }

    fn on_mouse_wheel_inner(
        &mut self,
        x: i32,
        y: i32,
        scroll: WheelScroll,
        hook_ms: Option<i64>,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        if !self.accepts_direct_feed(hook_ms) {
            if hook_ms.is_none() {
                // Scroll while paused / not recording must not
                // combine with the next recorded gesture.
                self.wheel_remainder = [(0, 0); 2];
            }
            return;
        }
        if !settings.enable_mouse_recording {
            self.wheel_remainder = [(0, 0); 2];
            // A filtered chord partner: recorded modifiers still
            // held must not remain as bare taps when released.
            self.mark_split_chord_modifiers();
            return;
        }
        let wheel_delta = self.accumulate_wheel_delta(scroll);
        // `RecordForm.SysHook_MouseEvent` calls `AddDelay` before the
        // `MouseCommand` constructor for every mouse event — the delay
        // clock is sampled before the coordinate/foreground-window work.
        self.add_delay(host, hook_ms);
        // Recorded chord partner: restore any modifier downs the
        // keyboard filter dropped before it.
        self.synthesize_filtered_modifiers(None);
        let cmd = if scroll.use_current_position {
            MouseCommand {
                mouse_event_code: scroll.code,
                wheel_delta,
                use_current_position_ignore_xy: true,
                coordinates_mode: CoordinatesMode::Absolute,
                ..Default::default()
            }
        } else {
            self.create_mouse(x, y, scroll.code, wheel_delta, host, settings)
                .0
        };
        self.add(shared(cmd));
    }

    /// Whole notches in `scroll`, carrying the sub-notch
    /// remainder per axis (see [`Recorder::on_mouse_wheel`]).
    /// The remainder is tagged with its `units_per_notch` scale:
    /// a step arriving on a different scale starts fresh rather
    /// than mixing units. A degenerate scale keeps the plain
    /// [`wheel_delta_units`] result and banks nothing.
    fn accumulate_wheel_delta(&mut self, scroll: WheelScroll) -> i32 {
        if scroll.units_per_notch <= 0 {
            self.wheel_remainder = [(0, 0); 2];
            return wheel_delta_units(scroll.raw_delta, scroll.units_per_notch);
        }
        let slot = usize::from(scroll.code == MouseEventCodes::HorizontalWheel);
        let (remainder, scale) = self.wheel_remainder[slot];
        let carried = if scale == scroll.units_per_notch {
            i64::from(remainder)
        } else {
            0
        };
        let total = carried + i64::from(scroll.raw_delta);
        let units = i64::from(scroll.units_per_notch);
        // Truncation toward zero, like the plain division: a
        // reversal first unwinds the banked remainder.
        let notches = total / units;
        self.wheel_remainder[slot] = ((total - notches * units) as i32, scroll.units_per_notch);
        // `notches` fits i32: it is bounded by the raw delta
        // plus a sub-notch remainder, divided by at least 1.
        notches as i32
    }

    /// macOS scroll feed — `delta_y` / `delta_x` are raw scroll
    /// lines (3 per notch, positive = up/right), recorded with
    /// `UseCurrentPositionIgnoreXY` semantics, one wheel command
    /// per axis that reaches a whole notch.
    ///
    /// A slow trackpad gesture arrives as many 1-line events.
    /// Rounding each event on its own (`round(delta / 3)`)
    /// recorded a zero-delta wheel command per event and lost
    /// the gesture entirely, while a stream of 2-line events
    /// inflated to a notch each. Instead the sub-notch remainder
    /// carries per axis: each event emits
    /// `round((remainder + delta) / 3)` notches and keeps the
    /// leftover line, so a single event behaves exactly as the
    /// plain rounding did and the recorded total over a gesture
    /// tracks the scrolled total within one line. An event that
    /// reaches no notch records nothing — no command, no delay —
    /// so the next recorded event's DELAY spans it.
    pub fn on_macos_scroll(
        &mut self,
        delta_y: i32,
        delta_x: i32,
        host: &dyn PlatformHost,
        settings: &Settings,
    ) {
        if !self.accepts_events() || !settings.enable_mouse_recording {
            // Scroll during a pause / with the filter off must not
            // accumulate into the next recorded gesture.
            self.macos_scroll_remainder = (0, 0);
            self.wheel_remainder = [(0, 0); 2];
            if self.accepts_events() && (delta_y != 0 || delta_x != 0) {
                // A filtered chord partner: recorded modifiers
                // still held must not remain as bare taps when
                // they are released.
                self.mark_split_chord_modifiers();
            }
            return;
        }
        for (delta, code, slot) in [
            (delta_y, MouseEventCodes::Wheel, 0usize),
            (delta_x, MouseEventCodes::HorizontalWheel, 1usize),
        ] {
            if delta == 0 {
                continue;
            }
            let remainder = if slot == 0 {
                self.macos_scroll_remainder.0
            } else {
                self.macos_scroll_remainder.1
            };
            let total = i64::from(remainder) + i64::from(delta);
            let units = i64::from(MACOS_SCROLL_UNITS_PER_NOTCH);
            // Round half away from zero, like `f64::round` on
            // `total / 3` (integer totals never land on a half).
            let notches = if total >= 0 {
                (total + units / 2) / units
            } else {
                -((-total + units / 2) / units)
            };
            let leftover = (total - notches * units) as i32;
            if slot == 0 {
                self.macos_scroll_remainder.0 = leftover;
            } else {
                self.macos_scroll_remainder.1 = leftover;
            }
            if notches == 0 {
                continue;
            }
            self.on_mouse_wheel_inner(
                0,
                0,
                WheelScroll {
                    code,
                    // `notches * 3` stays inside i32: `total` is an
                    // i32 delta plus a remainder in `-1..=1`.
                    raw_delta: (notches * units) as i32,
                    units_per_notch: MACOS_SCROLL_UNITS_PER_NOTCH,
                    use_current_position: true,
                },
                None,
                host,
                settings,
            );
        }
    }

    /// `RecordForm_Load` arms `_timeHolder = TimeGetTime()` only AFTER
    /// `SystemHook.InstallHooks` + `TimeBeginPeriod(2)` succeed; our
    /// `InputRecorder::start` runs before the platform hooks exist, so
    /// callers re-arm the clock here once the input source reports
    /// ready — otherwise hook/tap-install latency lands inside the
    /// first DELAY. Windows calls this when `InputHook` installs; the
    /// macOS `CGEventTap` path calls it on the ready handshake (the
    /// specified's `MacInputRecorder.Start` stamped the clock pre-tap,
    /// so this is a deliberate divergence that matches Windows
    /// semantics). No-op when not recording.
    pub fn input_source_ready(&mut self, host: &dyn PlatformHost) {
        if !self.recording {
            return;
        }
        let now = host.tick_count();
        self.ready_floor_ms = now;
        if self.commands.is_empty() {
            self.last_event_ms = now;
            return;
        }
        // Events beat the ready stamp (the capture handler is live
        // before tap install returns — on a consent-gated portal
        // that gap is seconds). Their leading DELAY measured from
        // `start`, i.e. it is install latency, not user timing:
        // drop it (all chunks of it — a gap over one DELAY field is
        // recorded as consecutive DELAYs, and consecutive leading
        // DELAYs can only be chunks of that one gap, since every
        // recorded event appends its command right after its delay).
        // The baseline already anchors at the last such event, so it
        // must NOT move to `now` — that would eat the gap to the next
        // event. Inter-event DELAYs recorded pre-ready are real and
        // stay.
        // Count first, then drain once: `remove(0)` in a loop is
        // O(n^2) when a long pre-ready gap split into many chunks
        // ahead of a long pre-ready event list.
        let leading_delays = self
            .commands
            .iter()
            .take_while(|c| {
                c.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_delay_command()
            })
            .count();
        self.commands.drain(..leading_delays);
    }
}

impl InputRecorder for Recorder {
    fn is_recording(&self) -> bool {
        self.recording
    }

    fn is_paused(&self) -> bool {
        self.paused
    }

    fn set_commands_changed(&mut self, callback: Option<Box<dyn FnMut() + Send>>) {
        self.commands_changed = callback;
    }

    /// `Start`: resets the delay clock and the delta-mode last point.
    /// The specified behaviour builds a fresh `RecordForm` per session, so a reused
    /// `Recorder` must also drop the previous session's pause/just-resumed
    /// flags and command list — otherwise a pause→stop→start cycle via the
    /// `InputRecorder` API would record nothing (`paused` stuck) and
    /// accumulate stale commands.
    fn start(&mut self, host: &dyn PlatformHost) -> bool {
        self.last_event_ms = host.tick_count();
        self.hook_epoch_floor_ms = self.last_event_ms;
        self.hook_finalized = false;
        self.ready_floor_ms = i64::MIN;
        self.mouse.clear();
        self.paused = false;
        // Arm the release suppression like `resume`: the chord
        // or strip click that started recording was pressed
        // before the gate opened, so its release has no
        // recorded press — and the empty-list check alone stops
        // covering it as soon as a mouse move (recorded by
        // default) or click lands first, letting the orphan
        // key/button release into the macro.
        self.just_resumed = true;
        self.just_resumed_mouse = true;
        self.filtered_keys_down.clear();
        self.filtered_buttons_down.clear();
        self.split_chord_modifiers.clear();
        self.pause_held_keys.clear();
        self.pause_held_buttons.clear();
        self.recorded_buttons_down.clear();
        self.drag_frame = None;
        self.drag_buttons.clear();
        self.last_primary_click = None;
        self.last_key_press_recorded = None;
        self.observed_keys_down.clear();
        self.uncertain_keys_down.clear();
        self.reopen_press_origin_gate();
        self.press_origins.clear();
        self.macos_scroll_remainder = (0, 0);
        self.wheel_remainder = [(0, 0); 2];
        self.commands.clear();
        self.recording = true;
        self.sync_accepting();
        true
    }

    fn pause(&mut self) {
        // Outside a live session there is nothing to pause — latching
        // `paused` on a stopped/never-started recorder only makes
        // `is_paused` lie until the next `start` clears it.
        if !self.recording {
            return;
        }
        // A sub-notch scroll remainder from before the pause must
        // not combine with the first scroll after resume.
        self.macos_scroll_remainder = (0, 0);
        self.wheel_remainder = [(0, 0); 2];
        // Mark holders now, not only at resume: stopping while
        // still paused must pair a holder released during the
        // pause (see `pause_held_keys` / `pause_held_buttons`).
        self.mark_pause_held_keys();
        self.mark_pause_held_buttons();
        self.mark_observed_keys_uncertain();
        self.paused = true;
        self.sync_accepting();
    }

    /// `Resume`: unpauses, arms the keyup suppression and resets the clock
    /// so the resume gap doesn't become a giant recorded delay.
    /// No-op outside a live session: a stray resume after `stop`
    /// must not re-arm the epoch floor / keyup suppression on the
    /// finished list.
    fn resume(&mut self, host: &dyn PlatformHost) {
        if !self.recording {
            return;
        }
        if self.paused {
            // A split-chord modifier (partner filtered out) may
            // have been released during the pause, where the
            // gate dropped its release: keeping its down would
            // leave the modifier held for every later command,
            // and keeping the split mark would let the next
            // genuine tap's release remove that tap as well.
            // Remove the down now, like `stop` does, but keep
            // the mark so a modifier still held through the
            // pause drops its release instead of orphaning it;
            // a fresh press clears the mark. With a recorded
            // partner the chord stands and the mark goes.
            for vk in self.split_chord_modifiers.clone() {
                match self.split_modifier_downs(vk) {
                    Some((indices, false)) => {
                        for index in indices.into_iter().rev() {
                            self.commands.remove(index);
                        }
                    }
                    Some((_, true)) => {
                        self.split_chord_modifiers.retain(|k| *k != vk);
                    }
                    None => {}
                }
            }
            // Re-mark holders after the split-chord cleanup
            // and any pause trim, so only downs still in the
            // list are marked (see `pause_held_keys`): a holder
            // released during the pause pairs on its first
            // press after resume, or at `stop` if never
            // re-pressed.
            self.mark_pause_held_keys();
            self.mark_pause_held_buttons();
            self.reopen_press_origin_gate();
            // A hook-channel wheel step queued before the pause
            // may have banked a sub-notch remainder while paused
            // (pause() cleared it, the tail dispatch re-banked);
            // it must not combine with post-resume scroll.
            self.wheel_remainder = [(0, 0); 2];
        }
        self.paused = false;
        self.just_resumed = true;
        self.just_resumed_mouse = true;
        self.last_event_ms = host.tick_count();
        self.hook_epoch_floor_ms = self.last_event_ms;
        self.sync_accepting();
    }

    fn clear(&mut self) {
        self.commands.clear();
        // Releases of presses the clear just emptied out have
        // nothing to pair with in the fresh list: arm the
        // start/resume suppression so a mouse move landing
        // first does not let them in as orphans.
        self.just_resumed = true;
        self.just_resumed_mouse = true;
        // `filtered_keys_down`/`filtered_buttons_down` and the
        // `recorded_buttons_down` pins deliberately survive: a
        // press filtered out before the clear is still physically
        // held, and its release must not record as an orphan into
        // the fresh list, nor pair with a different button's press
        // recorded after the clear.
        // Split-chord marks point at downs in the emptied list:
        // drop them, or a later fresh modifier tap would be
        // removed as if its partner had been filtered.
        self.split_chord_modifiers.clear();
        // Pause-held marks likewise point at downs in the
        // emptied list: drop them, or the next genuine press
        // would gain a synthesized orphan release.
        self.pause_held_keys.clear();
        self.pause_held_buttons.clear();
        // The pinned drag frame belongs to presses the clear
        // just emptied out; a later release has nothing in the
        // fresh list to pair with, and the next drag must choose
        // its frame afresh instead of inheriting the stale one.
        self.drag_frame = None;
        self.drag_buttons.clear();
        self.press_origins.clear();
        self.macos_scroll_remainder = (0, 0);
        self.wheel_remainder = [(0, 0); 2];
        // The offsets anchor points into the emptied list: reset it
        // so the next mouse event is a fresh first event (absolute /
        // relative fallthrough) instead of a delta from a point that
        // is no longer recorded. Pause/resume deliberately keeps the
        // anchor — the recorded chain is still intact there.
        self.mouse.clear();
    }

    fn trim_last_key_event(&mut self, settings: &Settings) {
        self.trim_last_key_event_for_trigger(settings, None);
    }

    fn trim_last_key_event_for_trigger(
        &mut self,
        settings: &Settings,
        trigger: Option<TriggerChord>,
    ) {
        // The `enable_keyboard_recording` gate pins at the most
        // recent key press — the trigger chord's last press,
        // drained to the command-list tail before this trim —
        // not at the live setting: turning the filter off after
        // a recorded trigger press must not leave that chord in
        // the macro, and turning it back on after a filtered-out
        // trigger press must not eat a genuine key event in its
        // place. Fall back to the live gate only when no key
        // press arrived this session.
        let enable_keyboard_recording = self
            .last_key_press_recorded
            .unwrap_or(settings.enable_keyboard_recording);
        // Resolve the origin marks to command indices by row
        // identity, pruning marks whose rows are gone.
        self.press_origins
            .retain(|(row, _)| row.upgrade().is_some());
        let index_by_row: std::collections::HashMap<*const (), usize> = self
            .commands
            .iter()
            .enumerate()
            .map(|(index, cmd)| (Arc::as_ptr(cmd) as *const (), index))
            .collect();
        let origins: Vec<(usize, PressOrigin)> = self
            .press_origins
            .iter()
            .filter_map(|(row, origin)| {
                let row = row.upgrade()?;
                index_by_row
                    .get(&(Arc::as_ptr(&row) as *const ()))
                    .map(|index| (*index, *origin))
            })
            .collect();
        remove_last_key_event_for_trigger_with_origins(
            &mut self.commands,
            enable_keyboard_recording,
            trigger,
            &origins,
        );
    }

    fn trim_last_mouse_clicks(&mut self, host: &dyn PlatformHost, settings: &Settings) {
        // Qualify the codes `RecordingMouse::create` actually stored: it
        // swaps L/R when the OS swaps buttons OR the user enabled
        // `invert_mouse_buttons`, so the trim must use the same effective
        // swap — with invert alone the trigger click is stored as Right*
        // and a host-only check would leave it in the macro while eating
        // an earlier genuine click stored as Left*. The swap that counts
        // is the one at the trigger press, not the live one: either
        // toggle can flip between that press and this trim, re-siding
        // the qualification onto a genuine click. The
        // `enable_mouse_recording` gate pins at the press too:
        // turning the filter off after a recorded trigger press
        // must not leave that click in the macro, and turning it
        // back on after a filtered-out trigger press must not
        // eat a genuine click in its place. Fall back to the live
        // swap and gate only when no primary press arrived this
        // session.
        let (swapped, enable_mouse_recording) = match self.last_primary_click {
            Some(LastPrimaryClick::Recorded { swapped }) => (swapped, true),
            // Gate pinned off; the swap side is never consulted.
            Some(LastPrimaryClick::Filtered) => (false, false),
            None => (
                host.mouse_buttons_swapped() || settings.invert_mouse_buttons,
                settings.enable_mouse_recording,
            ),
        };
        let removed = remove_last_mouse_clicks(&mut self.commands, swapped, enable_mouse_recording);
        if removed > 0 {
            // The trimmed click (typically the strip Pause button)
            // already moved the offsets anchor to its point, but it
            // is no longer in the recorded chain — playback's cursor
            // never goes there. Reset the anchor like `clear()` so
            // the next mouse event re-bases absolute/relative instead
            // of recording a delta from the trimmed point. At stop
            // this is inert (the session is over); at pause it is
            // what keeps the post-resume chain landing correctly.
            self.mouse.clear();
            // A trimmed primary press still awaiting its release
            // must not keep the drag frame pinned for the next
            // gesture; other buttons still held keep theirs.
            self.drag_buttons
                .retain(|b| *b != MouseEventCodes::LeftButtonDown);
            if self.drag_buttons.is_empty() {
                self.drag_frame = None;
            }
        }
    }

    /// `Stop` / `RemoveLastDelays`: trims trailing DELAY commands and
    /// returns a copy of the recorded list (the internal list is kept, like
    /// the specified `_commands`). The `num > 0` guard means index 0 is never
    /// removed — a recording can legitimately end as a lone `DELAY`.
    fn stop(&mut self) -> Vec<SharedCommand> {
        self.mark_observed_keys_uncertain();
        self.recording = false;
        // A stop-while-paused session is over, not paused.
        self.paused = false;
        self.hook_finalized = true;
        self.sync_accepting();
        // A split-chord modifier still held at stop (its partner
        // was filtered out) must not end the macro as an
        // unmatched down that leaves the modifier held for
        // whatever plays after it. With a recorded partner the
        // down stands, like any modifier held at stop.
        for vk in std::mem::take(&mut self.split_chord_modifiers) {
            if let Some((indices, false)) = self.split_modifier_downs(vk) {
                for index in indices.into_iter().rev() {
                    self.commands.remove(index);
                }
            }
        }
        while self.commands.len() > 1
            && self
                .commands
                .last()
                .map(|c| {
                    c.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_delay_command()
                })
                .unwrap_or(false)
        {
            self.commands.pop();
        }
        // A holder released during a pause and never re-pressed
        // (mark still present, down still unmatched) must not
        // end the macro as an orphan down. The end is the only
        // safe spot for the synthesized release: at resume it
        // would break a chord held through the pause, and a key
        // still held at stop plays back the same because
        // playback releases held input at finish. Keys pressed
        // after the last resume carry no mark and keep the
        // faithful-capture behaviour. Draining the marks keeps
        // a second `stop` from duplicating the releases; the
        // latest-event check guards downs the split-chord
        // cleanup above (or a trim) already removed. Buttons
        // pair on the side pinned at their recorded press,
        // released in place so the cursor does not teleport
        // back to the holder point.
        //
        // One reverse scan over both kinds, so the releases
        // land in reverse press order like a physical release:
        // emitting every key release before every button
        // release would drop a modifier before the button of a
        // modifier-drag, and the drop would lose its modifier.
        let held_keys = std::mem::take(&mut self.pause_held_keys);
        let held_buttons = std::mem::take(&mut self.pause_held_buttons);
        if !held_keys.is_empty() || !held_buttons.is_empty() {
            let mut decided_keys: Vec<i32> = Vec::new();
            let mut decided_buttons: Vec<MouseEventCodes> = Vec::new();
            let mut releases: Vec<SharedCommand> = Vec::new();
            for cmd in self.commands.iter().rev() {
                if let Some((vk, event)) = keyboard_info(cmd) {
                    if held_keys.contains(&vk) && !decided_keys.contains(&vk) {
                        decided_keys.push(vk);
                        if event == KeyboardEventType::KeyDown {
                            releases.push(shared(KeyboardCommand {
                                key_code: vk,
                                key_event_type: KeyboardEventType::KeyUp,
                            }));
                        }
                    }
                    continue;
                }
                let (stored_up, is_down) = match cmd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mouse_event_code()
                {
                    Some(MouseEventCodes::LeftButtonDown) => (MouseEventCodes::LeftButtonUp, true),
                    Some(MouseEventCodes::LeftButtonUp) => (MouseEventCodes::LeftButtonUp, false),
                    Some(MouseEventCodes::RightButtonDown) => {
                        (MouseEventCodes::RightButtonUp, true)
                    }
                    Some(MouseEventCodes::RightButtonUp) => (MouseEventCodes::RightButtonUp, false),
                    Some(MouseEventCodes::MiddleButtonDown) => {
                        (MouseEventCodes::MiddleButtonUp, true)
                    }
                    Some(MouseEventCodes::MiddleButtonUp) => {
                        (MouseEventCodes::MiddleButtonUp, false)
                    }
                    _ => continue,
                };
                if held_buttons.contains(&stored_up) && !decided_buttons.contains(&stored_up) {
                    decided_buttons.push(stored_up);
                    if is_down {
                        releases.push(shared(MouseCommand {
                            mouse_event_code: stored_up,
                            use_current_position_ignore_xy: true,
                            ..Default::default()
                        }));
                    }
                }
            }
            self.commands.extend(releases);
        }
        self.commands.clone()
    }
}

impl Recorder {
    /// Flip `recording` off (and the hook-time gate with it) WITHOUT the
    /// trailing-DELAY trim — the cross-platform design clears `_recording` BEFORE
    /// `UnhookWindowsHookEx`, so platform backends call this first, then
    /// unhook, then [`Recorder::stop`] for the trim + command list.
    /// Idempotent; hook-fed events bypass the `accepts_events` gate via
    /// `accepts_direct_feed` (they must reach the trim), while queued
    /// non-hook events still drop at dispatch.
    pub fn mark_stopped(&mut self) {
        self.mark_observed_keys_uncertain();
        self.recording = false;
        self.sync_accepting();
    }
}

// ---------- merge modes (MainForm.OnStopRecord / MainWindow merge) ----------

/// Port of the the desktop UI `RecordMode` / Avalonia `RecordMode` enum. Note the
/// specified converts `PlayThenRecord` to `Append` when playback finishes —
/// both merge identically here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordMergeMode {
    /// Recording replaces the whole list.
    Replace,
    /// Insert after the first selected row; falls back to `Replace` when
    /// nothing is selected (`RecordAt` early-returns to `Replace`).
    InsertAtCursor,
    /// Append to the end.
    Append,
    /// Playback finished, then append — merges exactly like `Append`.
    PlayThenRecord,
}

/// Result of [`merge_recorded`]: the new command list plus the data the UI
/// needs for its undo entry (`UndoEngine.LogAction(AddCommands, index,
/// serialized)` — the serialized payload is the UI's job).
pub struct MergeOutcome {
    pub commands: Vec<SharedCommand>,
    /// Index the undo action is anchored at (`undoIndex`).
    pub undo_index: usize,
    /// Human-readable summary, e.g. for status text or logging.
    pub undo_description: String,
}

/// Merge freshly recorded commands into the existing list per `mode`.
/// `selected_indices` are the UI's selected row indices (any order; the
/// smallest is used, matching C#'s ascending `SelectedIndices`).
///
/// C# logs the undo action unconditionally — even an empty recording — so
/// this always returns an outcome.
pub fn merge_recorded(
    existing: &[SharedCommand],
    recorded: Vec<SharedCommand>,
    mode: RecordMergeMode,
    selected_indices: &[usize],
) -> MergeOutcome {
    let recorded_len = recorded.len();
    let mut commands = existing.to_vec();

    let (undo_index, description) = match mode {
        RecordMergeMode::Replace => {
            commands = recorded;
            (0, format!("replace with {recorded_len} recorded commands"))
        }
        RecordMergeMode::InsertAtCursor => {
            match selected_indices.iter().copied().min() {
                // No selection -> Replace fallback (`RecordAt`).
                None => {
                    commands = recorded;
                    (0, format!("replace with {recorded_len} recorded commands"))
                }
                Some(first) => {
                    // `sel[0] + 1`, clamped into range (saturating: a
                    // stale huge selection must append, not overflow).
                    let at = first.saturating_add(1).min(commands.len());
                    // One splice, not per-command inserts: inserting a
                    // long recording command-by-command is O(n*m)
                    // memmoves and visibly hangs the UI on stop.
                    commands.splice(at..at, recorded);
                    (
                        at,
                        format!("insert {recorded_len} recorded commands at index {at}"),
                    )
                }
            }
        }
        RecordMergeMode::Append | RecordMergeMode::PlayThenRecord => {
            let at = commands.len();
            commands.extend(recorded);
            (at, format!("append {recorded_len} recorded commands"))
        }
    };

    MergeOutcome {
        commands,
        undo_index,
        undo_description: description,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::MockHost;
    use crate::primitives::Rect;

    fn shared_cmd(cmd: impl MacroCommand + 'static) -> SharedCommand {
        shared(cmd)
    }

    fn key(kb: &SharedCommand) -> (i32, KeyboardEventType) {
        kb.lock().unwrap().keyboard_key_info().unwrap()
    }

    fn mouse_code(cmd: &SharedCommand) -> Option<MouseEventCodes> {
        cmd.lock().unwrap().mouse_event_code()
    }

    #[test]
    fn coord_absolute_by_default() {
        let mut mouse = RecordingMouse::new();
        let host = MockHost::new();
        let settings = Settings::default();
        let cmd = mouse.create(
            100,
            50,
            MouseEventCodes::LeftButtonDown,
            0,
            &host,
            &settings,
        );
        assert_eq!(cmd.coordinates_mode, CoordinatesMode::Absolute);
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (100, 50));
    }

    #[test]
    fn coord_relative_to_foreground_inside_rect() {
        let mut host = MockHost::new();
        host.foreground_rect = Some(Rect::new(10, 20, 110, 120));
        let settings = Settings {
            record_relative_mouse_coords: true,
            ..Default::default()
        };
        let mut mouse = RecordingMouse::new();
        let cmd = mouse.create(30, 40, MouseEventCodes::Move, 0, &host, &settings);
        assert_eq!(
            cmd.coordinates_mode,
            CoordinatesMode::RelativeToForegroundWnd
        );
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (20, 20)); // 30-10, 40-20
    }

    #[test]
    fn coord_relative_falls_back_outside_rect_and_special() {
        let mut host = MockHost::new();
        host.foreground_rect = Some(Rect::new(10, 20, 110, 120));
        let settings = Settings {
            record_relative_mouse_coords: true,
            ..Default::default()
        };
        let mut mouse = RecordingMouse::new();
        // Outside the fg rect -> absolute.
        let cmd = mouse.create(500, 500, MouseEventCodes::Move, 0, &host, &settings);
        assert_eq!(cmd.coordinates_mode, CoordinatesMode::Absolute);
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (500, 500));
        // Special foreground (desktop/taskbar/self) -> absolute even inside.
        host.foreground_special = true;
        let cmd = mouse.create(30, 40, MouseEventCodes::Move, 0, &host, &settings);
        assert_eq!(cmd.coordinates_mode, CoordinatesMode::Absolute);
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (30, 40));
    }

    /// A drag is one gesture in one coordinate frame: the frame
    /// chosen at the recorded press holds for its moves and
    /// release even when the point leaves the foreground rect
    /// (relative press, absolute release would land the drop at
    /// the recorded screen point wherever the window sits at
    /// playback) or enters it (absolute press, relative release
    /// teleports the drop onto the window). The frame resets at
    /// the release, so the next drag chooses afresh.
    #[test]
    fn relative_drag_keeps_press_frame_across_rect_boundary() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_relative_mouse_coords = true;
        host.foreground_rect = Some(Rect::new(100, 100, 300, 300));
        // Press inside (relative), drag out, release outside.
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.on_mouse_move(350, 160, &host, &settings);
        rec.on_mouse_button(400, 90, MouseEventCodes::LeftButtonUp, &host, &settings);
        // Press outside (absolute), drag in, release inside.
        rec.on_mouse_button(500, 500, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.on_mouse_move(150, 150, &host, &settings);
        rec.on_mouse_button(160, 160, MouseEventCodes::LeftButtonUp, &host, &settings);
        // Frame reset: a fresh press inside is relative again.
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "Mouse : R50 : R50 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : R250 : R60 : Move : 0 : 0 : 0",
                "Mouse : R300 : R-10 : LeftButtonUp : 0 : 0 : 0",
                "Mouse : 500 : 500 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : 150 : 150 : Move : 0 : 0 : 0",
                "Mouse : 160 : 160 : LeftButtonUp : 0 : 0 : 0",
                "Mouse : R50 : R50 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : R50 : R50 : LeftButtonUp : 0 : 0 : 0",
            ]
        );
    }

    /// The window itself moving mid-drag (title-bar drag) keeps
    /// the recorded point steady in the relative frame: each
    /// event subtracts the rect origin at that event, matching
    /// playback, which adds the then-current origin back.
    #[test]
    fn relative_drag_window_moving_mid_drag_stays_relative() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_relative_mouse_coords = true;
        host.foreground_rect = Some(Rect::new(100, 100, 300, 300));
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.foreground_rect = Some(Rect::new(200, 100, 400, 300));
        rec.on_mouse_move(250, 150, &host, &settings);
        host.foreground_rect = Some(Rect::new(210, 110, 410, 310));
        rec.on_mouse_button(260, 160, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "Mouse : R50 : R50 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : R50 : R50 : Move : 0 : 0 : 0",
                "Mouse : R50 : R50 : LeftButtonUp : 0 : 0 : 0",
            ]
        );
    }

    /// A second button pressed mid-drag joins the pinned frame,
    /// and releasing the first button does not reset it while
    /// the second is still held.
    #[test]
    fn relative_drag_frame_held_until_last_button_releases() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_relative_mouse_coords = true;
        host.foreground_rect = Some(Rect::new(100, 100, 300, 300));
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.on_mouse_button(500, 500, MouseEventCodes::RightButtonDown, &host, &settings);
        rec.on_mouse_button(500, 500, MouseEventCodes::LeftButtonUp, &host, &settings);
        rec.on_mouse_move(160, 160, &host, &settings);
        rec.on_mouse_button(160, 160, MouseEventCodes::RightButtonUp, &host, &settings);
        rec.on_mouse_move(500, 500, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "Mouse : R50 : R50 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : R400 : R400 : RightButtonDown : 0 : 0 : 0",
                "Mouse : R400 : R400 : LeftButtonUp : 0 : 0 : 0",
                "Mouse : R60 : R60 : Move : 0 : 0 : 0",
                "Mouse : R60 : R60 : RightButtonUp : 0 : 0 : 0",
                "Mouse : 500 : 500 : Move : 0 : 0 : 0",
            ]
        );
    }

    /// The pinned frame also survives the foreground window
    /// turning special (desktop/taskbar) and the relative
    /// setting toggling off mid-drag: the release keeps
    /// subtracting the last foreground origin instead of
    /// switching to absolute coordinates for the drop.
    #[test]
    fn relative_drag_frame_survives_special_foreground_and_setting_toggle() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_relative_mouse_coords = true;
        host.foreground_rect = Some(Rect::new(100, 100, 300, 300));
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.foreground_special = true;
        settings.record_relative_mouse_coords = false;
        rec.on_mouse_button(400, 90, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "Mouse : R50 : R50 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : R300 : R-10 : LeftButtonUp : 0 : 0 : 0",
            ]
        );
    }

    /// Offsets mode: the press may be the first-event
    /// fallthrough (relative here), but the drag's frame is the
    /// delta chain — toggling offsets off mid-drag does not
    /// switch the release back to relative/absolute.
    #[test]
    fn offsets_drag_frame_survives_setting_toggle() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_mouse_offsets = true;
        settings.record_relative_mouse_coords = true;
        host.foreground_rect = Some(Rect::new(100, 100, 300, 300));
        rec.on_mouse_button(150, 150, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.record_mouse_offsets = false;
        rec.on_mouse_button(400, 90, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "Mouse : R50 : R50 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : C250 : C-60 : LeftButtonUp : 0 : 0 : 0",
            ]
        );
    }

    #[test]
    fn coord_offsets_delta_mode_and_first_event_fallthrough() {
        let host = MockHost::new();
        let mut settings = Settings {
            record_mouse_offsets: true,
            ..Default::default()
        };
        let mut mouse = RecordingMouse::new();
        // No last point yet -> falls through (relative off) to absolute.
        let cmd = mouse.create(100, 100, MouseEventCodes::Move, 0, &host, &settings);
        assert_eq!(cmd.coordinates_mode, CoordinatesMode::Absolute);
        let cmd = mouse.create(130, 90, MouseEventCodes::Move, 0, &host, &settings);
        assert_eq!(
            cmd.coordinates_mode,
            CoordinatesMode::RelativeToCurrentMousePosition
        );
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (30, -10));
        // Offsets win over relative mode when a last point exists.
        settings.record_relative_mouse_coords = true;
        let cmd = mouse.create(140, 95, MouseEventCodes::Move, 0, &host, &settings);
        assert_eq!(
            cmd.coordinates_mode,
            CoordinatesMode::RelativeToCurrentMousePosition
        );
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (10, 5));
    }

    /// Offsets mode across pause/resume: the delta anchor is the last
    /// RECORDED point, retained through pause. Mouse movement while
    /// paused is not recorded, so the first post-resume event is a
    /// delta from the pre-pause point — the playback cursor sits at
    /// that point when the delta applies, so the chain lands on the
    /// recorded position and stays relative (the point of offsets
    /// mode) instead of snapping absolute.
    #[test]
    fn offsets_anchor_retained_through_pause() {
        let host = MockHost::new();
        let settings = Settings {
            record_mouse_offsets: true,
            ..Default::default()
        };
        let mut rec = Recorder::new();
        assert!(rec.start(&host));
        rec.on_mouse_button(100, 100, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        // Not recorded while paused; must not move the anchor either.
        rec.on_mouse_button(999, 999, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.resume(&host);
        // Held through the pause; its release is the first
        // post-resume event and deltas from the pre-pause point.
        rec.on_mouse_button(160, 130, MouseEventCodes::LeftButtonUp, &host, &settings);
        let lines: Vec<String> = rec
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("Mouse : 100 : 100 :"), "{lines:?}");
        assert!(lines[1].starts_with("Mouse : C60 : C30 :"), "{lines:?}");
    }

    /// `clear()` empties the recorded list while recording continues,
    /// so the offsets anchor must reset with it: the next event is a
    /// fresh first event (absolute fallthrough), not a delta from a
    /// point that is no longer in the list — playback would apply
    /// that delta from wherever the cursor happens to be.
    #[test]
    fn clear_resets_offsets_anchor() {
        let host = MockHost::new();
        let settings = Settings {
            record_mouse_offsets: true,
            ..Default::default()
        };
        let mut rec = Recorder::new();
        assert!(rec.start(&host));
        rec.on_mouse_button(100, 100, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.on_mouse_button(130, 90, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.clear();
        assert_eq!(rec.command_count(), 0);
        rec.on_mouse_button(500, 500, MouseEventCodes::LeftButtonDown, &host, &settings);
        let line = rec.commands()[0].lock().unwrap().to_line();
        assert!(line.starts_with("Mouse : 500 : 500 :"), "{line}");
    }

    /// Pause via the strip button: the strip click is recorded before
    /// the pause mark, then trimmed — but the offsets anchor still
    /// points at the strip. The first click after resume must not be
    /// a delta from that trimmed point (playback's cursor never went
    /// there, so the delta lands nowhere near the recorded spot);
    /// trimming a recorded click resets the anchor like `clear()`,
    /// so the next event re-bases absolute.
    #[test]
    fn pause_click_trim_resets_offsets_anchor() {
        let (mut rec, mut host, settings) = started_recorder(0);
        let settings = Settings {
            record_mouse_offsets: true,
            ..settings
        };
        host.tick_ms = 10;
        rec.on_mouse_button(100, 100, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(100, 100, MouseEventCodes::LeftButtonUp, &host, &settings);
        // Strip Pause click: recorded, then pause + trim removes it.
        host.tick_ms = 30;
        rec.on_mouse_button(500, 500, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(500, 500, MouseEventCodes::LeftButtonUp, &host, &settings);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(160, 130, MouseEventCodes::LeftButtonDown, &host, &settings);
        let line = rec.commands().last().unwrap().lock().unwrap().to_line();
        assert!(line.starts_with("Mouse : 160 : 130 :"), "{line}");
        // The chain re-bases from there: the next event is a delta
        // from (160, 130) again.
        host.tick_ms = 120;
        rec.on_mouse_button(170, 140, MouseEventCodes::LeftButtonUp, &host, &settings);
        let line = rec.commands().last().unwrap().lock().unwrap().to_line();
        assert!(line.starts_with("Mouse : C10 : C10 :"), "{line}");
    }

    #[test]
    fn wheel_records_coords_too() {
        let mut host = MockHost::new();
        let settings = Settings {
            record_relative_mouse_coords: true,
            ..Default::default()
        };
        host.foreground_rect = Some(Rect::new(0, 0, 200, 200));
        let mut mouse = RecordingMouse::new();
        let cmd = mouse.create(50, 60, MouseEventCodes::Wheel, 2, &host, &settings);
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::Wheel);
        assert_eq!(cmd.wheel_delta, 2);
        assert_eq!(
            cmd.coordinates_mode,
            CoordinatesMode::RelativeToForegroundWnd
        );
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (50, 60));
    }

    #[test]
    fn button_swap_left_right() {
        let mut host = MockHost::new();
        host.buttons_swapped = true;
        let settings = Settings::default();
        let mut mouse = RecordingMouse::new();
        let cmd = mouse.create(0, 0, MouseEventCodes::LeftButtonDown, 0, &host, &settings);
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::RightButtonDown);
        let cmd = mouse.create(0, 0, MouseEventCodes::RightButtonUp, 0, &host, &settings);
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::LeftButtonUp);
        // Non-button codes unaffected.
        let cmd = mouse.create(0, 0, MouseEventCodes::MiddleButtonDown, 0, &host, &settings);
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::MiddleButtonDown);
        // settings.invert_mouse_buttons alone also swaps.
        let mut host2 = MockHost::new();
        host2.buttons_swapped = false;
        let settings2 = Settings {
            invert_mouse_buttons: true,
            ..Default::default()
        };
        let cmd = mouse.create(0, 0, MouseEventCodes::LeftButtonUp, 0, &host2, &settings2);
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::RightButtonUp);
    }

    #[test]
    fn wheel_delta_units_truncates_like_csharp() {
        assert_eq!(wheel_delta_units(240, WINDOWS_WHEEL_DELTA), 2);
        assert_eq!(wheel_delta_units(-130, WINDOWS_WHEEL_DELTA), -1);
        assert_eq!(wheel_delta_units(0, WINDOWS_WHEEL_DELTA), 0);
    }

    #[test]
    fn windows_wheel_field_delta_keeps_low_word_like_systemhook() {
        // the specification `(int)mouseData / 65536 / 120` divides the WHOLE
        // DWORD — the low MK_* word contaminates negative deltas.
        // delta -120 + MK_CONTROL(0x08): 0xFF880008 -> -7864312 -> -119 -> 0.
        // The cross-platform design's clean-high-word formula would record -1 here.
        let raw = windows_wheel_field_delta(0xFF88_0008);
        assert_eq!(wheel_delta_units(raw, WINDOWS_WHEEL_DELTA), 0);
        // Same delta with a clear low word still gives -1.
        assert_eq!(
            wheel_delta_units(windows_wheel_field_delta(0xFF88_0000), WINDOWS_WHEEL_DELTA),
            -1
        );
        // Positive deltas ignore the low word: 240 + MK_SHIFT(0x04) -> 2.
        assert_eq!(
            wheel_delta_units(windows_wheel_field_delta(0x00F0_0004), WINDOWS_WHEEL_DELTA),
            2
        );
    }

    #[test]
    fn windows_wheel_low_word_contamination_records_zero_delta() {
        // End-to-end through `on_mouse_wheel`: mouseData =
        // (delta -120 << 16) | MK_CONTROL(0x08) must record WheelDelta 0,
        // matching the reference behaviour (not the cross-platform design's -1).
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 5;
        rec.on_mouse_wheel(
            1,
            2,
            WheelScroll {
                code: MouseEventCodes::Wheel,
                raw_delta: windows_wheel_field_delta(0xFF88_0008),
                units_per_notch: WINDOWS_WHEEL_DELTA,
                use_current_position: false,
            },
            &host,
            &settings,
        );
        let m = rec.commands()[1].lock().unwrap();
        assert_eq!(m.describe()[2], "Wheel: 0");
    }

    // ---- Recorder state machine ----

    fn started_recorder(tick: i64) -> (Recorder, MockHost, Settings) {
        let mut host = MockHost::new();
        host.tick_ms = tick;
        let settings = Settings::default();
        let mut rec = Recorder::new();
        assert!(rec.start(&host));
        assert!(rec.is_recording());
        (rec, host, settings)
    }

    #[test]
    fn delay_inserted_only_when_delta_over_1ms() {
        let (mut rec, mut host, settings) = started_recorder(1000);
        host.tick_ms = 1001; // delta = 1 -> no delay
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 1);
        host.tick_ms = 1010; // delta = 9 -> delay 9 then key
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 3);
        assert_eq!(rec.commands()[1].lock().unwrap().command_name(), "DELAY");
        let d = rec.commands()[1].lock().unwrap();
        assert!(d.describe()[1] == "9");
    }

    fn delay_values(rec: &Recorder) -> Vec<i64> {
        rec.commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().delay_milliseconds().map(i64::from))
            .collect()
    }

    /// A gap longer than one DELAY field (i32 ms, ~24.8 days — recording
    /// left idle, or suspend time on a tick clock that counts it) must
    /// be split across consecutive DELAYs summing to the full gap, not
    /// clamped to a single i32::MAX. The split form must also survive
    /// a save/load round-trip in both serialize shapes.
    #[test]
    fn long_gap_split_across_delays_and_round_trips() {
        let gap = i32::MAX as i64 + 12_345;
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = gap;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(delay_values(&rec), vec![i32::MAX as i64, 12_345]);
        assert_eq!(rec.command_count(), 3);

        for text in [
            crate::mcr_write::serialize_commands(rec.commands()),
            crate::mcr_write::serialize_commands_with_delay_prefixes(rec.commands()),
        ] {
            let parsed = crate::mcr::parse_commands(&text).unwrap();
            let total: i64 = parsed
                .iter()
                .filter_map(|c| c.lock().unwrap().delay_milliseconds().map(i64::from))
                .sum();
            assert_eq!(total, gap, "round-trip via {text:?}");
            assert_eq!(parsed.len(), 3, "round-trip via {text:?}");
        }

        // Boundary: exactly i32::MAX stays one DELAY, one ms more splits.
        for (tick, expected) in [
            (i32::MAX as i64, vec![i32::MAX as i64]),
            (i32::MAX as i64 + 1, vec![i32::MAX as i64, 1]),
        ] {
            let (mut rec, mut host, settings) = started_recorder(0);
            host.tick_ms = tick;
            rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
            assert_eq!(delay_values(&rec), expected);
        }
    }

    /// An absurd clock reading (mixed clock domains, broken backend)
    /// must neither overflow nor allocate unbounded DELAY chunks: the
    /// recorded total is capped, and the event itself still records.
    #[test]
    fn absurd_gap_is_capped_not_unbounded() {
        let (mut rec, mut host, settings) = started_recorder(i64::MIN);
        host.tick_ms = i64::MAX;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        let delays = delay_values(&rec);
        assert_eq!(delays.len(), 10_000);
        assert_eq!(delays.iter().sum::<i64>(), i32::MAX as i64 * 10_000);
        assert_eq!(
            rec.commands()
                .last()
                .unwrap()
                .lock()
                .unwrap()
                .command_name(),
            "KEYBOARD"
        );
    }

    /// A long pause is excluded from the recorded timing: resume
    /// re-arms the delay clock, so even a 40-day pause contributes
    /// nothing and the next gap measures from the resume.
    #[test]
    fn long_pause_contributes_no_delay() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        host.tick_ms += 40 * 24 * 60 * 60 * 1000;
        rec.resume(&host);
        host.tick_ms += 100;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(delay_values(&rec), vec![10, 100]);
    }

    /// Direct-feed clock stepping backwards: the spanning delta is
    /// negative and records no DELAY (never a negative/wrapped one),
    /// the baseline re-arms at the stepped-back reading, and later
    /// gaps are measured normally from there.
    #[test]
    fn backwards_clock_step_drops_one_delta_then_recovers() {
        let (mut rec, mut host, settings) = started_recorder(10_000);
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 5_000;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        assert!(delay_values(&rec).is_empty());
        host.tick_ms = 5_100;
        rec.on_key_event(0x43, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(delay_values(&rec), vec![100]);
    }

    /// Hook-feed stamps arriving slightly out of order: the late stamp
    /// records no DELAY and must not rewind the baseline, or the next
    /// gap would be inflated by the rewind amount.
    #[test]
    fn hook_out_of_order_stamp_does_not_rewind_baseline() {
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 10_000, &host, &settings);
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 9_990, &host, &settings);
        rec.on_key_event_at(0x43, KeyboardEventType::KeyDown, 10_100, &host, &settings);
        assert_eq!(delay_values(&rec), vec![10_000, 100]);
    }

    /// A split leading gap recorded before the input source reported
    /// ready is install latency: every chunk is dropped, not just the
    /// first, and the next gap still measures from the last event.
    #[test]
    fn input_source_ready_drops_all_leading_delay_chunks() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = i32::MAX as i64 + 5_000;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 3);
        rec.input_source_ready(&host);
        assert_eq!(rec.command_count(), 1);
        host.tick_ms += 100;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(delay_values(&rec), vec![100]);
    }

    /// Scripted clock for the `TimeGetTime` double-read test: each
    /// `tick_count()` pops the next queued value; the last value repeats.
    struct SeqTickHost {
        ticks: std::sync::Mutex<std::collections::VecDeque<i64>>,
    }

    impl SeqTickHost {
        fn new(ticks: &[i64]) -> Self {
            Self {
                ticks: std::sync::Mutex::new(ticks.iter().copied().collect()),
            }
        }
    }

    impl PlatformHost for SeqTickHost {
        fn tick_count(&self) -> i64 {
            let mut q = self.ticks.lock().unwrap();
            if q.len() > 1 {
                q.pop_front().unwrap()
            } else {
                *q.front().unwrap_or(&0)
            }
        }
    }

    /// `SysHook_*Event` samples `TimeGetTime()` twice per event: the
    /// DELAY delta uses the FIRST sample, `_timeHolder` is re-armed with
    /// the SECOND. The next event's delta must therefore be measured
    /// from the second sample of the previous event — NOT from the
    /// timestamp that produced its own DELAY (that would inflate every
    /// DELAY by the inter-sample gap).
    #[test]
    fn delay_baseline_uses_second_clock_sample() {
        // start() consumes 1000; event1 reads 1010 (delta sample) then
        // 1015 (baseline re-arm); event2 reads 1030 then 1032.
        let host = SeqTickHost::new(&[1000, 1010, 1015, 1030, 1032]);
        let settings = Settings::default();
        let mut rec = Recorder::new();
        assert!(rec.start(&host));

        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        // delta = 1010 - 1000 = 10 -> DELAY 10; baseline re-armed to 1015.
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        // delta = 1030 - 1015 = 15 (single-sample code would give 20).
        assert_eq!(rec.command_count(), 4);
        assert_eq!(rec.commands()[0].lock().unwrap().command_name(), "DELAY");
        assert_eq!(rec.commands()[0].lock().unwrap().describe()[1], "10");
        assert_eq!(rec.commands()[2].lock().unwrap().command_name(), "DELAY");
        assert_eq!(rec.commands()[2].lock().unwrap().describe()[1], "15");
    }

    #[test]
    fn delay_not_fired_to_commands_changed_but_command_is() {
        let (mut rec, mut host, settings) = started_recorder(0);
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fired2 = fired.clone();
        rec.set_commands_changed(Some(Box::new(move || {
            fired2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })));
        host.tick_ms = 50;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(fired.load(std::sync::atomic::Ordering::Relaxed), 1); // only the key command, not the DELAY
    }

    #[test]
    fn keyup_suppressed_on_empty_list_and_after_resume() {
        let (mut rec, mut host, settings) = started_recorder(0);
        // First keyup with empty list -> skipped.
        host.tick_ms = 5;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(rec.command_count(), 0);
        // Keydown recorded; following keyup recorded (list non-empty).
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 12;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(rec.command_count(), 4); // delay+key @10, delay+keyup @12
                                            // Pause + resume: next keyup skipped even though list is non-empty.
        let before = rec.command_count();
        rec.pause();
        host.tick_ms = 20;
        rec.resume(&host);
        rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(rec.command_count(), before);
        // A keydown clears just_resumed.
        host.tick_ms = 25;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 27;
        rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);
        assert!(rec.command_count() > before);
    }

    #[test]
    fn repeated_keyups_stay_suppressed_until_next_keydown() {
        // `_justResumed` is only cleared inside the add block — a
        // SKIPPED keyup leaves it set, so a second keyup before any
        // keydown is dropped too.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.resume(&host);
        let before = rec.command_count();
        host.tick_ms = 22;
        rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);
        host.tick_ms = 24;
        rec.on_key_event(0x43, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(rec.command_count(), before);
    }

    /// A key pressed before pause and released after resume must keep
    /// its recorded KeyDown/KeyUp pair: the just-resumed suppression
    /// exists for the resume chord (whose KeyDown happened while
    /// paused and was never recorded), but applying it to a held
    /// modifier leaves that modifier down for every later command at
    /// playback. The held release must not consume the suppression
    /// either — the resume chord's own KeyUp still drops.
    #[test]
    fn key_held_through_pause_records_its_release_after_resume() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0xA0, KeyboardEventType::KeyDown, &host, &settings); // LSHIFT
        host.tick_ms = 20;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        // Shift was held through the pause; its release pairs with the
        // recorded KeyDown and must record.
        host.tick_ms = 110;
        rec.on_key_event(0xA0, KeyboardEventType::KeyUp, &host, &settings);
        // Resume-chord key: KeyDown was never recorded, so its KeyUp
        // is still suppressed.
        host.tick_ms = 120;
        rec.on_key_event(0x51, KeyboardEventType::KeyUp, &host, &settings);
        host.tick_ms = 130;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);

        let keys: Vec<(i32, KeyboardEventType)> = rec
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().keyboard_key_info())
            .collect();
        assert_eq!(
            keys,
            vec![
                (0xA0, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
                (0xA0, KeyboardEventType::KeyUp),
                (0x42, KeyboardEventType::KeyDown),
                (0x42, KeyboardEventType::KeyUp),
            ]
        );
    }

    /// Mouse analogue of the keyup suppression: a button pressed
    /// before recording started (or while paused) and released after
    /// start/resume has no recorded press to pair with — recording
    /// the release alone teleports the playback cursor to the
    /// release point and fires a stray button-up there. A button
    /// whose press WAS recorded before the pause must still record
    /// its release after resume, or playback drags on with the
    /// button held. Stored codes are L/R-swapped when the OS or
    /// settings swap buttons, so the pairing check must compare in
    /// stored-code space.
    #[test]
    fn button_release_without_recorded_press_dropped_at_start_and_after_resume() {
        let (mut rec, mut host, settings) = started_recorder(0);
        // Released after start, pressed before it: dropped, no delay.
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(rec.command_count(), 0);
        // A real click pair records normally.
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        let before = rec.command_count();
        // Pressed while paused, released after resume: dropped.
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(9, 9, MouseEventCodes::RightButtonUp, &host, &settings);
        assert_eq!(rec.command_count(), before);
        // Pressed before pause, held through it, released after
        // resume: the release pairs with the recorded press.
        host.tick_ms = 120;
        rec.on_mouse_button(7, 7, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 200;
        rec.resume(&host);
        host.tick_ms = 210;
        rec.on_mouse_button(7, 7, MouseEventCodes::LeftButtonUp, &host, &settings);
        let codes: Vec<MouseEventCodes> = rec.commands().iter().filter_map(mouse_code).collect();
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // Swapped buttons: raw Left is stored as Right; the held
        // release must still find its recorded press.
        let settings = Settings {
            invert_mouse_buttons: true,
            ..Default::default()
        };
        let mut rec = Recorder::new();
        host.tick_ms = 300;
        assert!(rec.start(&host));
        host.tick_ms = 310;
        rec.on_mouse_button(1, 1, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 400;
        rec.resume(&host);
        host.tick_ms = 410;
        rec.on_mouse_button(1, 1, MouseEventCodes::LeftButtonUp, &host, &settings);
        let codes: Vec<MouseEventCodes> = rec.commands().iter().filter_map(mouse_code).collect();
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp,
            ]
        );
    }

    /// Side buttons record as raw codes 523 (press) / 524
    /// (release), with 525 for a double-click press. A 524 whose
    /// press was never recorded (pressed before start or while
    /// paused, released after) must drop like the other buttons:
    /// playback of a lone 524 only repositions the cursor to the
    /// The start hotkey (or the strip Record click) is pressed
    /// before recording begins and released after it: that
    /// release has no recorded press and must drop even when a
    /// mouse move — recorded by default — lands first and the
    /// command list is no longer empty. The empty-list check
    /// alone let the orphan key/button release into the macro,
    /// where playback fires a stray release (and, for a button,
    /// teleports the cursor to the release point). `start`
    /// arms the same suppression `resume` does; the first
    /// recorded key press clears it, so a genuine pair after
    /// the start still records whole.
    #[test]
    fn start_hotkey_release_dropped_even_after_first_mouse_move() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_move(50, 50, &host, &settings);
        let after_move = rec.command_count();
        assert!(after_move > 0);
        // Start-chord releases: no recorded press for either.
        host.tick_ms = 20;
        rec.on_key_event(0x52, KeyboardEventType::KeyUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(rec.command_count(), after_move);
        // A genuine key pair after the start records whole.
        host.tick_ms = 40;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 50;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        let keys: Vec<(i32, KeyboardEventType)> = rec
            .commands()
            .iter()
            .filter_map(keyboard_info)
            .collect();
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );
    }

    /// release point. A press recorded before a pause still pairs
    /// with its release after resume, for both press forms.
    #[test]
    fn side_button_release_without_recorded_press_dropped() {
        let (mut rec, mut host, settings) = started_recorder(0);
        // Released after start, pressed before it: dropped, no delay.
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::Other(524), &host, &settings);
        assert_eq!(rec.command_count(), 0);
        // Pressed before pause, held through it, released after
        // resume: the release pairs with the recorded press.
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::Other(523), &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(50, 50, MouseEventCodes::Other(524), &host, &settings);
        // Double-click press form (525) pairs the same way.
        host.tick_ms = 120;
        rec.on_mouse_button(5, 5, MouseEventCodes::Other(525), &host, &settings);
        rec.pause();
        host.tick_ms = 200;
        rec.resume(&host);
        host.tick_ms = 210;
        rec.on_mouse_button(60, 60, MouseEventCodes::Other(524), &host, &settings);
        let codes: Vec<MouseEventCodes> = rec.commands().iter().filter_map(mouse_code).collect();
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::Other(523),
                MouseEventCodes::Other(524),
                MouseEventCodes::Other(525),
                MouseEventCodes::Other(524),
            ]
        );
        // Pressed while paused, released after resume, with only a
        // completed pair in the list: dropped.
        let before = rec.command_count();
        rec.pause();
        host.tick_ms = 300;
        rec.resume(&host);
        host.tick_ms = 310;
        rec.on_mouse_button(9, 9, MouseEventCodes::Other(524), &host, &settings);
        assert_eq!(rec.command_count(), before);
    }

    #[test]
    fn pause_and_recording_gate_events() {
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.pause();
        assert!(rec.is_paused());
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        rec.on_mouse_move(1, 1, &host, &settings);
        assert_eq!(rec.command_count(), 0);
        rec.resume(&host);
        host.tick_ms = 20;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 2); // delay(10ms resume gap) + keydown
                                            // Not recording -> nothing.
        rec.stop();
        host.tick_ms = 30;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 2);
    }

    #[test]
    fn keyboard_recording_disabled_and_keypress_never_recorded() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 5;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 0);
        settings.enable_keyboard_recording = true;
        rec.on_key_event(0x41, KeyboardEventType::KeyPress, &host, &settings);
        assert_eq!(rec.command_count(), 0);
    }

    #[test]
    fn mouse_move_requires_record_mouse_moves() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 5;
        rec.on_mouse_move(10, 10, &host, &settings);
        assert_eq!(rec.command_count(), 2); // delay(5ms) + move
        settings.record_mouse_moves = false;
        host.tick_ms = 10;
        rec.on_mouse_move(11, 11, &host, &settings);
        assert_eq!(rec.command_count(), 2); // skipped before AddDelay — clock untouched
                                            // Buttons still record (delta measured from the last RECORDED event).
        rec.on_mouse_button(12, 12, MouseEventCodes::LeftButtonDown, &host, &settings);
        assert_eq!(rec.command_count(), 4); // delay(5ms) + button down
    }

    #[test]
    fn mouse_wheel_zero_delta_recorded_and_units_normalized() {
        let (mut rec, mut host, settings) = started_recorder(0);
        let scroll = |raw| WheelScroll {
            code: MouseEventCodes::Wheel,
            raw_delta: raw,
            units_per_notch: WINDOWS_WHEEL_DELTA,
            use_current_position: false,
        };
        host.tick_ms = 5;
        // `SysHook_MouseEvent` adds the command unconditionally —
        // even a zero WheelDelta is recorded.
        rec.on_mouse_wheel(1, 2, scroll(0), &host, &settings);
        assert_eq!(rec.command_count(), 2); // delay(5ms) + wheel-zero
        host.tick_ms = 10;
        rec.on_mouse_wheel(1, 2, scroll(240), &host, &settings);
        assert_eq!(rec.command_count(), 4); // delay + wheel-zero + delay + wheel
        let m = rec.commands()[3].lock().unwrap();
        assert_eq!(m.mouse_event_code(), Some(MouseEventCodes::Wheel));
        // Wheel describe column is "Wheel: <delta>".
        assert_eq!(m.describe()[2], "Wheel: 2");
    }

    #[test]
    fn mouse_wheel_sub_notch_deltas_accumulate_per_axis() {
        // High-resolution wheels report fractions of a notch
        // (e.g. 60 of 120 units per step). Truncating each step
        // on its own records a zero-delta command per step and
        // loses the scroll entirely on playback; the remainder
        // must carry per axis until a whole notch completes.
        let (mut rec, mut host, settings) = started_recorder(0);
        let mut tick = 0;
        let mut feed = |rec: &mut Recorder, host: &mut MockHost, code, raw| {
            tick += 5;
            host.tick_ms = tick;
            rec.on_mouse_wheel(
                1,
                2,
                WheelScroll {
                    code,
                    raw_delta: raw,
                    units_per_notch: WINDOWS_WHEEL_DELTA,
                    use_current_position: false,
                },
                host,
                &settings,
            );
        };
        // Axes accumulate independently.
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 60);
        feed(&mut rec, &mut host, MouseEventCodes::HorizontalWheel, 60);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 60);
        feed(&mut rec, &mut host, MouseEventCodes::HorizontalWheel, 60);
        // Negative steps complete a notch the same way.
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, -40);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, -40);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, -40);
        // A direction reversal unwinds the banked remainder
        // instead of completing a notch in the old direction.
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 100);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, -100);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 100);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 20);
        // A pause drops the banked remainder: scroll during the
        // pause records nothing and must not combine with the
        // first scroll after resume.
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 60);
        rec.pause();
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 60);
        rec.resume(&host);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 60);
        feed(&mut rec, &mut host, MouseEventCodes::Wheel, 60);

        let deltas: Vec<String> = rec
            .commands()
            .iter()
            .filter_map(|cmd| {
                let cmd = cmd.lock().unwrap();
                cmd.mouse_event_code().map(|_| cmd.describe()[2].clone())
            })
            .collect();
        assert_eq!(
            deltas,
            vec![
                "Wheel: 0",
                "HorizontalWheel: 0",
                "Wheel: 1",
                "HorizontalWheel: 1",
                "Wheel: 0",
                "Wheel: 0",
                "Wheel: -1",
                "Wheel: 0",
                "Wheel: 0",
                "Wheel: 0",
                "Wheel: 1",
                "Wheel: 0",
                "Wheel: 0",
                "Wheel: 1",
            ]
        );
    }

    #[test]
    fn stop_trims_trailing_delays() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 5;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 50;
        // Craft trailing delays directly (a real event always follows its
        // delay, so the tail can only come from list edits):
        rec.commands.push(shared_cmd(DelayCommand {
            pause_in_milliseconds: 7,
            randomize: false,
            randomize_milliseconds: 0,
        }));
        rec.commands.push(shared_cmd(DelayCommand {
            pause_in_milliseconds: 9,
            randomize: false,
            randomize_milliseconds: 0,
        }));
        let out = rec.stop();
        assert!(!rec.is_recording());
        assert_eq!(out.len(), 2); // keydown + its preceding? recount: delay5? let's see
                                  // commands were: [delay?, keydown, delay, delay] -> trimmed to first two
        assert_eq!(out[0].lock().unwrap().command_name(), "DELAY");
        assert_eq!(out[1].lock().unwrap().command_name(), "KEYBOARD");
    }

    #[test]
    fn stop_keeps_index_zero_delay_like_csharp() {
        // The trailing-delay trim in `stop` itself never removes
        // index 0, so a lone delay already in the list at stop
        // is kept. The pause/stop trims no longer leave such a
        // remainder behind a trimmed trigger click or chord
        // (see `pause_trigger_only_delays_do_not_survive_trim`).
        let (mut rec, _host, _settings) = started_recorder(0);
        rec.commands.push(shared_cmd(DelayCommand {
            pause_in_milliseconds: 500,
            randomize: false,
            randomize_milliseconds: 0,
        }));
        let out = rec.stop();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].lock().unwrap().command_name(), "DELAY");
    }

    #[test]
    fn trim_last_key_event_removes_modifiers_and_first_key() {
        let mk = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let mut cmds = vec![
            mk(0x41), // 0 real key — kept (flag already consumed)
            mk(160),  // 1 modifier — removed
            mk(0x42), // 2 real key — removed (first non-modifier)
            mk(163),  // 3 modifier — removed
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            }), // 4 delay — kept
        ];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(cmds.len(), 2);
        assert_eq!(key(&cmds[0]), (0x41, KeyboardEventType::KeyDown));
        assert_eq!(cmds[1].lock().unwrap().command_name(), "DELAY");
        // Disabled setting -> no-op.
        let mut cmds2 = vec![mk(0x41), mk(0x42), mk(0x43)];
        assert!(!remove_last_key_event(&mut cmds2, false));
        assert_eq!(cmds2.len(), 3);
    }

    /// Pausing (or stopping) before anything genuine was recorded
    /// leaves only the trigger chord in the list: the trim must
    /// still remove it whole, or pause-held pairing later
    /// synthesizes its releases and the macro gains a trigger
    /// tap the user never meant to record. A genuine event ahead
    /// of the chord — including a genuine modifier chorded with
    /// a kept key/click — must survive.
    #[test]
    fn trim_last_key_event_trims_chord_that_is_whole_list() {
        let mk = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let delay = || {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let vks = |cmds: &[SharedCommand]| -> Vec<i32> {
            cmds.iter()
                .filter_map(keyboard_info)
                .map(|(c, _)| c)
                .collect()
        };

        // Chord alone, bare trigger alone, delay + trigger,
        // modifier split from the trigger by its delay, and a
        // two-modifier chord: nothing but the trigger and its
        // delays is in the list, so nothing remains at all.
        for (mut cmds, want_len) in [
            (vec![mk(162), mk(0x52)], 0),
            (vec![mk(0x52)], 0),
            (vec![delay(), mk(0x52)], 0),
            (vec![mk(162), delay(), mk(0x52)], 0),
            (vec![mk(160), mk(162), mk(0x52)], 0),
        ] {
            assert!(remove_last_key_event(&mut cmds, true));
            assert_eq!(cmds.len(), want_len);
            assert_eq!(vks(&cmds), Vec::<i32>::new());
        }

        // Genuine key ahead of a bare trigger: only the trigger goes.
        let mut cmds = vec![mk(0x41), mk(0x52)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![0x41]);

        // Genuine modifier chorded with a kept key: the modifier
        // at index 0 belongs to the genuine chord, not the
        // trigger, and stays.
        let mut cmds = vec![
            mk(162),
            mk(0x41),
            shared_cmd(KeyboardCommand {
                key_code: 0x41,
                key_event_type: KeyboardEventType::KeyUp,
            }),
            mk(0x52),
        ];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![162, 0x41, 0x41]);

        // Same for a genuine modifier held over a kept click.
        let click = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let mut cmds = vec![
            mk(162),
            click(MouseEventCodes::LeftButtonDown),
            click(MouseEventCodes::LeftButtonUp),
            mk(0x52),
        ];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![162]);
        assert_eq!(cmds.len(), 3);

        // Disabled gate: even a chord-only list is untouched.
        let mut cmds = vec![mk(162), mk(0x52)];
        assert!(!remove_last_key_event(&mut cmds, false));
        assert_eq!(vks(&cmds), vec![162, 0x52]);
    }

    /// With the trigger chord identified, a genuine key
    /// queued after the trigger press survives the trim —
    /// the list-only trim eats it as the tail-most key —
    /// while the chord itself, its auto-repeats, its drained
    /// release, and its partnerless modifiers still go. A
    /// known chord with no matching press removes nothing.
    #[test]
    fn trim_for_trigger_keeps_genuine_key_queued_after_trigger() {
        let down = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let up = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            })
        };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });
        use KeyboardEventType::{KeyDown, KeyUp};

        // Genuine tap queued after the trigger press: the
        // chord goes, the tap stays whole.
        let mut cmds = vec![down(162), down(0x52), down(0x41), up(0x41)];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(keys(&cmds), vec![(0x41, KeyDown), (0x41, KeyUp)]);

        // Trigger tap drained whole, modifier release and a
        // genuine non-chord modifier tap behind it: only the
        // chord goes.
        let mut cmds = vec![
            down(162),
            down(0x52),
            up(0x52),
            up(162),
            down(160),
            up(160),
            down(0x41),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![(160, KeyDown), (160, KeyUp), (0x41, KeyDown)]
        );

        // Auto-repeat presses of the held trigger, split by
        // a genuine click queued mid-hold, all go; the click
        // and the genuine key behind stay.
        let click = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let mut cmds = vec![
            down(162),
            down(0x52),
            click(MouseEventCodes::LeftButtonDown),
            click(MouseEventCodes::LeftButtonUp),
            down(0x52),
            down(0x41),
            up(0x41),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        // The click was genuinely chorded with the held
        // modifier, so its press stays; both trigger
        // presses go.
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x41, KeyDown), (0x41, KeyUp)]
        );
        assert_eq!(cmds.len(), 5);

        // A genuine re-press of the trigger key behind a
        // genuine key (the trigger release was gated) and a
        // genuine superset chord behind the trigger both
        // stay; only the trigger press goes.
        let mut cmds = vec![
            down(162),
            down(0x52),
            down(0x41),
            down(0x52),
            up(0x52),
            up(0x41),
            up(162),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![
                (162, KeyDown),
                (0x41, KeyDown),
                (0x52, KeyDown),
                (0x52, KeyUp),
                (0x41, KeyUp),
                (162, KeyUp),
            ]
        );
        let mut cmds = vec![
            down(162),
            down(0x52),
            down(160),
            down(0x52),
            up(0x52),
            up(160),
            up(162),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![
                (162, KeyDown),
                (160, KeyDown),
                (0x52, KeyDown),
                (0x52, KeyUp),
                (160, KeyUp),
                (162, KeyUp),
            ]
        );

        // The chord modifier genuinely chorded with kept
        // content — a click ahead of the trigger, or the
        // genuine key behind it before its release — stays
        // with its release; only the main key goes.
        let mut cmds = vec![
            down(162),
            click(MouseEventCodes::LeftButtonDown),
            click(MouseEventCodes::LeftButtonUp),
            down(0x52),
            down(0x41),
            up(0x41),
            up(162),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x41, KeyDown), (0x41, KeyUp), (162, KeyUp)]
        );
        let mut cmds = vec![down(162), down(0x52), down(0x41), up(162), up(0x41)];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x41, KeyDown), (162, KeyUp), (0x41, KeyUp)]
        );

        // Modifier-only trigger: its press goes, the genuine
        // key ahead of it and queued after it both stay.
        let ctrl_only = Some(TriggerChord {
            key: 162,
            modifiers: HotkeyModifiers::NONE,
        });
        let mut cmds = vec![down(0x41), up(0x41), down(162), down(0x42), up(0x42)];
        assert!(remove_last_key_event_for_trigger(
            &mut cmds, true, ctrl_only
        ));
        assert_eq!(
            keys(&cmds),
            vec![
                (0x41, KeyDown),
                (0x41, KeyUp),
                (0x42, KeyDown),
                (0x42, KeyUp),
            ]
        );
        // Its drained tap behind a genuine key likewise.
        let mut cmds = vec![down(0x41), up(0x41), down(162), up(162), down(0x42)];
        assert!(remove_last_key_event_for_trigger(
            &mut cmds, true, ctrl_only
        ));
        assert_eq!(
            keys(&cmds),
            vec![(0x41, KeyDown), (0x41, KeyUp), (0x42, KeyDown)]
        );

        // Identity mismatch: no press of the chord in the
        // list, so nothing is eaten in its place — neither a
        // genuine tap of another key nor a bare tap of the
        // main key without the chord modifiers.
        let mut cmds = vec![down(0x41), up(0x41)];
        assert!(!remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(keys(&cmds), vec![(0x41, KeyDown), (0x41, KeyUp)]);
        let mut cmds = vec![down(0x52), up(0x52), down(0x41)];
        assert!(!remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![(0x52, KeyDown), (0x52, KeyUp), (0x41, KeyDown)]
        );

        // Disabled gate and unknown identity keep the old
        // behaviour: the gate trims nothing, and `None`
        // falls back to the list-only trim.
        let mut cmds = vec![down(162), down(0x52), down(0x41), up(0x41)];
        assert!(!remove_last_key_event_for_trigger(&mut cmds, false, ctrl_r));
        assert_eq!(cmds.len(), 4);
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, None));
        assert_eq!(keys(&cmds), vec![(162, KeyDown), (0x52, KeyDown)]);
    }

    /// Pin the re-press residual documented on
    /// [`remove_last_key_event_for_trigger`] for the
    /// unmarked (identity-only) trim: a second press
    /// of the trigger key separated only by delay, move, or
    /// modifier rows is trimmed as auto-repeat at every
    /// delay magnitude and modifier shape, because each
    /// list is identical to its held-trigger mirror (slow
    /// repeat settings, holding the chord while moving the
    /// mouse, repeat continuing across a modifier change).
    /// Two balanced taps likewise lose the tail-most, and a
    /// genuine press held into the chord is eaten with it.
    /// Keeping any of these would risk playing the
    /// pause/stop chord itself back.
    #[test]
    fn trim_for_trigger_repress_shape_reads_as_auto_repeat() {
        let down = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let up = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            })
        };
        let delay = |ms: i32| {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: ms,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let mv = || {
            shared_cmd(MouseCommand {
                mouse_event_code: MouseEventCodes::Move,
                ..Default::default()
            })
        };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });
        use KeyboardEventType::{KeyDown, KeyUp};

        // Long delay and move rows between the presses, the
        // second press balanced: still the repeat segment;
        // only the delay/move rows survive.
        let mut cmds = vec![
            down(162),
            down(0x52),
            delay(5_000),
            mv(),
            mv(),
            down(0x52),
            up(0x52),
            up(162),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(keys(&cmds), Vec::new());
        assert_eq!(cmds.len(), 3);

        // The same shape at a short, repeat-like delay trims
        // identically — magnitude is not consulted.
        let mut cmds = vec![
            down(162),
            down(0x52),
            delay(250),
            down(0x52),
            up(0x52),
            up(162),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert!(cmds.is_empty());

        // Modifier released before the second press: a bare
        // second press is repeat across the release, not a
        // genuine bare re-press, and goes with the chord.
        let mut cmds = vec![
            down(162),
            down(0x52),
            up(162),
            delay(5_000),
            down(0x52),
            up(0x52),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert!(cmds.is_empty());

        // Modifier cycled between the presses: the second
        // main press still joins the segment; the modifier
        // re-press itself is a genuine row after the trigger
        // and stays, to pair or chord after resume.
        let mut cmds = vec![
            down(162),
            down(0x52),
            up(162),
            down(162),
            down(0x52),
            up(0x52),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(keys(&cmds), vec![(162, KeyDown)]);

        // Two balanced taps a long delay apart: the
        // tail-most is taken as the trigger, the first tap
        // and its modifier stay whole.
        let mut cmds = vec![
            down(162),
            down(0x52),
            up(0x52),
            delay(5_000),
            down(0x52),
            up(0x52),
            up(162),
        ];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );
        assert_eq!(cmds.len(), 5);

        // A genuine press held into the chord (delay/move
        // rows, then the modifier, then the trigger press)
        // is eaten with the segment: its mirror is a
        // subset-matched trigger press whose modifier
        // completed mid-hold, which must not leak.
        let mut cmds = vec![down(0x52), delay(5_000), mv(), down(162), down(0x52)];
        assert!(remove_last_key_event_for_trigger(&mut cmds, true, ctrl_r));
        assert_eq!(keys(&cmds), Vec::new());
        assert_eq!(cmds.len(), 2);
    }

    /// With press origins marked by the feed, the shapes
    /// pinned above separate: a fresh second press is a
    /// genuine re-press and stays whole, a repeat second
    /// press is auto-repeat and trims with the trigger,
    /// and a fresh bare press ahead of the trigger is a
    /// separate hold that survives.
    #[test]
    fn trim_for_trigger_with_origins_keeps_fresh_repress() {
        let down = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let up = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            })
        };
        let delay = |ms: i32| {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: ms,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });
        use KeyboardEventType::{KeyDown, KeyUp};
        use PressOrigin::{Fresh, Repeat};

        // Trigger press, delay, genuine fresh re-press
        // balanced, modifier release: only the trigger
        // press goes; the genuine chord stays whole.
        let mut cmds = vec![
            down(162),
            down(0x52),
            delay(5_000),
            down(0x52),
            up(0x52),
            up(162),
        ];
        let origins = [(1, Fresh), (3, Fresh)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );

        // The same list with the second press marked
        // repeat is a held trigger: everything trims.
        let mut cmds = vec![
            down(162),
            down(0x52),
            delay(5_000),
            down(0x52),
            up(0x52),
            up(162),
        ];
        let origins = [(1, Fresh), (3, Repeat)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(keys(&cmds), Vec::new());
        assert!(cmds.is_empty());

        // Two balanced taps, both fresh: the first tap is
        // the trigger that fired, the second is genuine.
        let mut cmds = vec![
            down(162),
            down(0x52),
            up(0x52),
            delay(5_000),
            down(0x52),
            up(0x52),
            up(162),
        ];
        let origins = [(1, Fresh), (4, Fresh)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );

        // A fresh bare press ahead of the trigger (its
        // release row dropped) is a separate hold: the
        // chord trims, the bare press stays.
        let mut cmds = vec![down(0x52), delay(5_000), down(162), down(0x52)];
        let origins = [(0, Fresh), (3, Fresh)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(keys(&cmds), vec![(0x52, KeyDown)]);

        // The held-into-the-chord shape stays legacy: a
        // repeat candidate takes the fresh press its hold
        // began with, whose subset-trigger mirror must not
        // leak.
        let mut cmds = vec![down(0x52), delay(5_000), down(162), down(0x52)];
        let origins = [(0, Fresh), (3, Repeat)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(keys(&cmds), Vec::new());
    }

    /// End to end through the feed: the trigger chord, a
    /// release and genuine re-press queued in the dispatch
    /// race, then pause + trim — the genuine tap survives.
    /// A held trigger's auto-repeat still trims whole, and
    /// a repeat drained after the gate closed (origin
    /// unknown) keeps the legacy trim.
    #[test]
    fn recorder_marks_press_origins_for_trigger_trim() {
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        use KeyboardEventType::{KeyDown, KeyUp};
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });

        let (mut rec, mut host, settings) = started_recorder(0);
        for (tick, vk, event) in [
            (0, 162, KeyDown),
            (10, 0x52, KeyDown),
            (20, 0x52, KeyUp),
            (30, 0x52, KeyDown),
            (40, 0x52, KeyUp),
            (50, 162, KeyUp),
        ] {
            host.tick_ms = tick;
            rec.on_key_event(vk, event, &host, &settings);
        }
        rec.pause();
        rec.trim_last_key_event_for_trigger(&settings, ctrl_r);
        assert_eq!(
            keys(rec.commands()),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );

        // Held trigger: the second press has no release
        // between, so the feed marks it repeat.
        let (mut rec, mut host, settings) = started_recorder(0);
        for (tick, vk, event) in [(0, 162, KeyDown), (10, 0x52, KeyDown), (300, 0x52, KeyDown)] {
            host.tick_ms = tick;
            rec.on_key_event(vk, event, &host, &settings);
        }
        rec.pause();
        rec.trim_last_key_event_for_trigger(&settings, ctrl_r);
        assert_eq!(rec.command_count(), 0);

        // Repeat drained after the gate closed: the key was
        // down at the stop mark, so the drained press is
        // unmarked and trims with its hold as before.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 0;
        rec.on_key_event(162, KeyDown, &host, &settings);
        host.tick_ms = 10;
        rec.on_key_event(0x52, KeyDown, &host, &settings);
        rec.mark_stopped();
        rec.on_key_event_at(0x52, KeyDown, 300, &host, &settings);
        rec.trim_last_key_event_for_trigger(&settings, ctrl_r);
        assert_eq!(rec.command_count(), 0);
    }

    /// Pin the shared-modifier residual: a fresh re-press
    /// still holding the chord modifier, whose release has
    /// not drained, keeps only its bare press. The list and
    /// origins are identical to the mirror — the modifier
    /// released unseen (its release gated by the pause/stop)
    /// before a genuine bare re-press — so no rule separates
    /// them; keeping the modifier would chord the mirror's
    /// bare press and orphan the modifier down, the error
    /// the partnerless-modifier trim exists to avoid. Once
    /// the modifier release drains behind the re-press, the
    /// chord stays whole (pinned above).
    #[test]
    fn trim_for_trigger_shared_modifier_repress_keeps_bare_press() {
        let down = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let up = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            })
        };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });
        use KeyboardEventType::{KeyDown, KeyUp};
        use PressOrigin::Fresh;

        // Re-press still held at the trim, modifier release
        // not drained: only the bare re-press stays.
        let mut cmds = vec![down(162), down(0x52), up(0x52), down(0x52)];
        let origins = [(1, Fresh), (3, Fresh)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(keys(&cmds), vec![(0x52, KeyDown)]);

        // Re-press balanced, modifier still held: the bare
        // tap stays, without its modifier.
        let mut cmds = vec![down(162), down(0x52), up(0x52), down(0x52), up(0x52)];
        let origins = [(1, Fresh), (3, Fresh)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(keys(&cmds), vec![(0x52, KeyDown), (0x52, KeyUp)]);
    }

    /// Pin the disarmed-hotkey residual: the earliest exact
    /// press is taken as the one that fired. If the hotkey
    /// was disarmed mid-session, that press was genuine and
    /// the later exact press fired — but the list and
    /// origins are identical to the fired-first mirror (a
    /// genuine re-press queued in the dispatch race), and
    /// nothing in the feed reports the armed state, so no
    /// rule separates them. Separating it needs the caller
    /// to report which press fired, not a list heuristic.
    #[test]
    fn trim_for_trigger_disarmed_first_press_mirror_is_pinned() {
        let down = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let up = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            })
        };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });
        use KeyboardEventType::{KeyDown, KeyUp};
        use PressOrigin::Fresh;

        // Two exact taps, modifier cycled between them: the
        // first tap trims, the second stays whole.
        let mut cmds = vec![
            down(162),
            down(0x52),
            up(0x52),
            up(162),
            down(162),
            down(0x52),
            up(0x52),
            up(162),
        ];
        let origins = [(1, Fresh), (5, Fresh)];
        assert!(remove_last_key_event_for_trigger_with_origins(
            &mut cmds, true, ctrl_r, &origins
        ));
        assert_eq!(
            keys(&cmds),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );
    }

    /// A key pressed while the gate was closed (during a
    /// pause, or before `start`) and held into the reopened
    /// gate: its first auto-repeat after resume/start is
    /// not a press the feed saw begin, so it must carry no
    /// origin mark rather than `Fresh` — the feed cannot
    /// vouch that a release preceded it. The next repeat
    /// is `Repeat`, and a release seen after the reopen
    /// resolves the key so its next press is `Fresh` again.
    /// The trim shapes that rely on a fresh re-press still
    /// hold: a trigger press that is the first press after
    /// resume (now unmarked) still trims ahead of a fresh
    /// re-press, and a genuine tap recorded before the
    /// pause still survives that trigger.
    #[test]
    fn first_press_after_gate_reopens_is_unmarked_not_fresh() {
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };
        let marks = |rec: &Recorder| -> Vec<PressOrigin> {
            rec.press_origins
                .iter()
                .map(|(_, origin)| *origin)
                .collect()
        };
        use KeyboardEventType::{KeyDown, KeyUp};
        let ctrl_r = Some(TriggerChord {
            key: 0x52,
            modifiers: HotkeyModifiers::CONTROL,
        });

        // Pressed unseen during the pause, held into the
        // resume: first repeat unmarked, second `Repeat`,
        // then a seen release makes the next press `Fresh`.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        for (tick, event) in [(110, KeyDown), (400, KeyDown), (500, KeyUp), (600, KeyDown)] {
            host.tick_ms = tick;
            rec.on_key_event(0x52, event, &host, &settings);
        }
        assert_eq!(marks(&rec), vec![PressOrigin::Repeat, PressOrigin::Fresh]);

        // Released first after the resume: the release was
        // seen, so the next press is genuinely `Fresh`.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x52, KeyUp, &host, &settings);
        host.tick_ms = 200;
        rec.on_key_event(0x52, KeyDown, &host, &settings);
        assert_eq!(marks(&rec), vec![PressOrigin::Fresh]);

        // Trigger press is the first press after resume,
        // genuine fresh re-press queued behind it: only
        // the trigger press trims, the re-press chord stays
        // whole once the modifier release drains.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        for (tick, vk, event) in [
            (110, 162, KeyDown),
            (120, 0x52, KeyDown),
            (130, 0x52, KeyUp),
            (140, 0x52, KeyDown),
            (150, 0x52, KeyUp),
            (160, 162, KeyUp),
        ] {
            host.tick_ms = tick;
            rec.on_key_event(vk, event, &host, &settings);
        }
        rec.pause();
        rec.trim_last_key_event_for_trigger(&settings, ctrl_r);
        assert_eq!(
            keys(rec.commands()),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );

        // Genuine exact tap before the pause, trigger press
        // first after resume: the genuine tap survives.
        let (mut rec, mut host, settings) = started_recorder(0);
        for (tick, vk, event) in [
            (0, 162, KeyDown),
            (10, 0x52, KeyDown),
            (20, 0x52, KeyUp),
            (30, 162, KeyUp),
        ] {
            host.tick_ms = tick;
            rec.on_key_event(vk, event, &host, &settings);
        }
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(162, KeyDown, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x52, KeyDown, &host, &settings);
        rec.pause();
        rec.trim_last_key_event_for_trigger(&settings, ctrl_r);
        assert_eq!(
            keys(rec.commands()),
            vec![(162, KeyDown), (0x52, KeyDown), (0x52, KeyUp), (162, KeyUp)]
        );
    }

    /// End to end: record starts, the pause chord is the first
    /// thing recorded, pause + trim, then resume and record a
    /// genuine pair — the finished macro is the genuine pair
    /// only, with no synthesized trigger tap. Stopping while
    /// still paused likewise pairs nothing, while a genuine
    /// holder ahead of the chord still pairs at stop.
    #[test]
    fn pause_with_only_trigger_chord_recorded_keeps_no_tap() {
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };

        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 1;
        rec.on_key_event(0x52, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(rec.command_count(), 0);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(
            keys(&rec.stop()),
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );

        // Stop while still paused: no trigger tap is synthesized.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 1;
        rec.on_key_event(0x52, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(&rec.stop()), Vec::new());

        // Genuine holder ahead of the chord: it alone pairs.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 1;
        rec.on_key_event(0x52, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(
            keys(&rec.stop()),
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );
    }

    #[test]
    fn trim_last_mouse_clicks_scans_whole_tail_not_just_trailing() {
        let mk = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        // Click down, unrelated move, click up — the scan skips
        // the move and reaches index 0, so both halves of a
        // strip click split by a move are removed.
        let mut cmds = vec![
            mk(MouseEventCodes::LeftButtonDown),
            mk(MouseEventCodes::Move),
            mk(MouseEventCodes::LeftButtonUp),
        ];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 2);
        assert_eq!(cmds.len(), 1);
        assert_eq!(mouse_code(&cmds[0]), Some(MouseEventCodes::Move));

        // Non-trailing removal: click pair separated by other commands.
        let mut cmds = vec![
            shared_cmd(KeyboardCommand {
                key_code: 1,
                key_event_type: KeyboardEventType::KeyDown,
            }), // 0
            mk(MouseEventCodes::LeftButtonDown), // 1
            mk(MouseEventCodes::Move),           // 2
            mk(MouseEventCodes::LeftButtonUp),   // 3
        ];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 2);
        assert_eq!(cmds.len(), 2);
        assert_eq!(mouse_code(&cmds[1]), Some(MouseEventCodes::Move));
    }

    #[test]
    fn trim_last_mouse_clicks_swap_aware() {
        let mk = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        // Swapped: Right* codes qualify, Left* do not.
        // [kb, RightDown, kb, RightUp] swapped -> removes the Right pair.
        let mut cmds = vec![
            shared_cmd(KeyboardCommand {
                key_code: 1,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            mk(MouseEventCodes::RightButtonDown),
            shared_cmd(KeyboardCommand {
                key_code: 2,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            mk(MouseEventCodes::RightButtonUp),
        ];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, true, true), 2);
        assert_eq!(cmds.len(), 2);
        // Same Left* commands unswapped -> qualify; swapped -> do not.
        let mut cmds = vec![
            mk(MouseEventCodes::LeftButtonDown),
            shared_cmd(KeyboardCommand {
                key_code: 1,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            mk(MouseEventCodes::LeftButtonUp),
        ];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 2);
        assert_eq!(cmds.len(), 1);
        let mut cmds = vec![
            mk(MouseEventCodes::LeftButtonDown),
            shared_cmd(KeyboardCommand {
                key_code: 1,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            mk(MouseEventCodes::LeftButtonUp),
        ];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, true, true), 0);
        assert_eq!(cmds.len(), 3);
    }

    /// The pause/stop trigger click is stored under the swap in
    /// effect at its press (its release side is pinned there), so
    /// toggling `invert_mouse_buttons` or the OS button swap
    /// between that press and the trim must not re-side the trim:
    /// qualifying by the live swap leaves the trigger click in the
    /// macro and instead eats an earlier genuine click stored on
    /// the opposite side.
    #[test]
    fn trim_last_mouse_clicks_uses_swap_at_trigger_press() {
        let codes = |rec: &Recorder| -> Vec<MouseEventCodes> {
            rec.commands().iter().filter_map(mouse_code).collect()
        };

        // Genuine Left pair (invert off), trigger press stored as
        // Right (invert on), invert toggled back off mid-hold: the
        // trim must remove the Right trigger pair, not the Left
        // genuine pair.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.invert_mouse_buttons = true;
        host.tick_ms = 30;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.invert_mouse_buttons = false;
        host.tick_ms = 40;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // Mirror image: genuine Right pair, trigger stored as Left,
        // invert toggled on before the trim.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.invert_mouse_buttons = true;
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp,
            ]
        );

        // The OS button swap toggling between the trigger press
        // and the trim pins the same way.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.buttons_swapped = true;
        host.tick_ms = 30;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.buttons_swapped = false;
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );
    }

    /// The pause/stop trim gate must follow the mouse-recording
    /// filter at the trigger press, not the live one: toggling
    /// `enable_mouse_recording` between that press and the trim
    /// either leaves a recorded trigger click in the macro
    /// (filter turned off) or eats an earlier genuine click when
    /// the trigger press was filtered out (filter turned on).
    #[test]
    fn trim_last_mouse_clicks_uses_mouse_gate_at_trigger_press() {
        let codes = |rec: &Recorder| -> Vec<MouseEventCodes> {
            rec.commands().iter().filter_map(mouse_code).collect()
        };
        let genuine_pair = vec![
            MouseEventCodes::LeftButtonDown,
            MouseEventCodes::LeftButtonUp,
        ];

        // Trigger pair recorded, filter turned off before the
        // trim: the trigger pair must still be removed.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.enable_mouse_recording = false;
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec), genuine_pair);

        // Filter turned off mid-hold: the pairing release still
        // records, and the trim must remove the whole trigger pair.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 40;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec), genuine_pair);

        // Trigger press filtered out, filter turned back on before
        // the trim: nothing of the trigger was recorded, so the
        // genuine pair must survive untouched.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 30;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.enable_mouse_recording = true;
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec), genuine_pair);
    }

    /// Pausing or stopping via the record strip before anything
    /// genuine was recorded leaves only the strip click in the
    /// list: the trim must still remove it whole, or the press
    /// survives as an orphan down that the resume click's
    /// release (or pause-held pairing at `stop`) completes into
    /// a recorded click on the strip. The press may sit at
    /// index 0 split from its release by a delay, a move, or a
    /// wheel event, arrive in double-click form (raw 515, stored
    /// verbatim under either button swap), or stand alone when
    /// activation beat the release into the list. Genuine
    /// content ahead of the strip click — a click, a drag, a
    /// double-click, a wheel event — must survive untouched.
    #[test]
    fn trim_last_mouse_clicks_whole_list_strip_click() {
        use MouseEventCodes as M;
        let mk = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let delay = || {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let codes = |cmds: &[SharedCommand]| -> Vec<MouseEventCodes> {
            cmds.iter().filter_map(mouse_code).collect()
        };

        // Strip click alone in its recorded shapes: nothing
        // remains but a split move/wheel — a split or leading
        // delay timed only the strip click and goes with it.
        for (mut cmds, swapped, want_len, want_removed) in [
            (
                vec![mk(M::LeftButtonDown), mk(M::LeftButtonUp)],
                false,
                0,
                2,
            ),
            (vec![mk(M::LeftButtonDown)], false, 0, 1),
            (
                vec![mk(M::LeftButtonDown), delay(), mk(M::LeftButtonUp)],
                false,
                0,
                3,
            ),
            (
                vec![delay(), mk(M::LeftButtonDown), mk(M::LeftButtonUp)],
                false,
                0,
                3,
            ),
            (
                vec![mk(M::LeftButtonDown), mk(M::Move), mk(M::LeftButtonUp)],
                false,
                1,
                2,
            ),
            (
                vec![mk(M::LeftButtonDown), mk(M::Wheel), mk(M::LeftButtonUp)],
                false,
                1,
                2,
            ),
            (vec![mk(M::Other(515)), mk(M::LeftButtonUp)], false, 0, 2),
            (vec![mk(M::Other(515)), mk(M::RightButtonUp)], true, 0, 2),
            (
                vec![mk(M::RightButtonDown), mk(M::RightButtonUp)],
                true,
                0,
                2,
            ),
        ] {
            assert_eq!(
                remove_last_mouse_clicks(&mut cmds, swapped, true),
                want_removed
            );
            assert_eq!(cmds.len(), want_len);
            assert!(codes(&cmds).iter().all(|c| matches!(c, M::Move | M::Wheel)));
        }

        // Genuine content ahead of the strip click survives: a
        // plain click, a drag, a double-click, and a wheel event,
        // with the strip click in plain and double-click form.
        for (mut cmds, want) in [
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                ],
                vec![M::LeftButtonDown, M::LeftButtonUp],
            ),
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                    mk(M::Other(515)),
                    mk(M::LeftButtonUp),
                ],
                vec![M::LeftButtonDown, M::LeftButtonUp],
            ),
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::Move),
                    mk(M::LeftButtonUp),
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                ],
                vec![M::LeftButtonDown, M::Move, M::LeftButtonUp],
            ),
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                    mk(M::Other(515)),
                    mk(M::LeftButtonUp),
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                ],
                vec![
                    M::LeftButtonDown,
                    M::LeftButtonUp,
                    M::Other(515),
                    M::LeftButtonUp,
                ],
            ),
            (
                vec![mk(M::Wheel), mk(M::LeftButtonDown), mk(M::LeftButtonUp)],
                vec![M::Wheel],
            ),
        ] {
            assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 2);
            assert_eq!(codes(&cmds), want);
        }

        // Lone strip press after genuine content (its release
        // never reached the list): only the press goes, the
        // genuine release ahead of it is not eaten.
        for (mut cmds, want) in [
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                    mk(M::LeftButtonDown),
                ],
                vec![M::LeftButtonDown, M::LeftButtonUp],
            ),
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                    mk(M::Other(515)),
                ],
                vec![M::LeftButtonDown, M::LeftButtonUp],
            ),
            (
                vec![
                    mk(M::LeftButtonDown),
                    mk(M::LeftButtonUp),
                    mk(M::LeftButtonDown),
                    mk(M::Wheel),
                ],
                vec![M::LeftButtonDown, M::LeftButtonUp, M::Wheel],
            ),
        ] {
            assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 1);
            assert_eq!(codes(&cmds), want);
        }

        // Disabled gate / wrong swap side: a strip-click-only
        // list is untouched.
        let mut cmds = vec![mk(M::LeftButtonDown), mk(M::LeftButtonUp)];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, false, false), 0);
        assert_eq!(cmds.len(), 2);
        let mut cmds = vec![mk(M::RightButtonDown), mk(M::RightButtonUp)];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 0);
        assert_eq!(cmds.len(), 2);
    }

    /// End to end: record starts, the strip Pause click is the
    /// first thing recorded, pause + trim, then resume — the
    /// resume click's release must not pair with a leftover
    /// press, and the finished macro is the genuine click after
    /// resume only. Stopping while still paused, stopping on
    /// the strip click alone, and a press whose release never
    /// reached the list likewise keep no strip click, while a
    /// genuine click or wheel event ahead of the strip click
    /// survives the pause.
    #[test]
    fn pause_strip_click_only_recorded_keeps_no_click() {
        use MouseEventCodes as M;
        let codes = |cmds: &[SharedCommand]| -> Vec<MouseEventCodes> {
            cmds.iter().filter_map(mouse_code).collect()
        };
        let click =
            |rec: &mut Recorder, host: &mut MockHost, settings: &Settings, x: i32, down_ms: i64| {
                host.tick_ms = down_ms;
                rec.on_mouse_button(x, 10, M::LeftButtonDown, host, settings);
                host.tick_ms = down_ms + 1;
                rec.on_mouse_button(x, 10, M::LeftButtonUp, host, settings);
            };

        // Pause on the only click, resume (its release lands
        // after resume), record a genuine click: genuine only.
        let (mut rec, mut host, settings) = started_recorder(0);
        click(&mut rec, &mut host, &settings, 20, 0);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(rec.command_count(), 0);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 101;
        rec.on_mouse_button(20, 10, M::LeftButtonUp, &host, &settings);
        click(&mut rec, &mut host, &settings, 50, 110);
        assert_eq!(codes(&rec.stop()), vec![M::LeftButtonDown, M::LeftButtonUp]);

        // Stop while still paused: no strip click is synthesized
        // or left orphaned.
        let (mut rec, mut host, settings) = started_recorder(0);
        click(&mut rec, &mut host, &settings, 20, 0);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec.stop()), Vec::new());
        assert_eq!(rec.command_count(), 0);

        // Press alone at pause (activation beat the release):
        // pause-held pairing must not complete it into a click.
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_mouse_button(20, 10, M::LeftButtonDown, &host, &settings);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec.stop()), Vec::new());

        // Strip Stop click alone, and a lone press at stop.
        let (mut rec, mut host, settings) = started_recorder(0);
        click(&mut rec, &mut host, &settings, 20, 0);
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec.stop()), Vec::new());
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_mouse_button(20, 10, M::LeftButtonDown, &host, &settings);
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(codes(&rec.stop()), Vec::new());

        // Genuine click first, then the strip pause click:
        // the genuine click survives, and a second genuine
        // click after resume joins it — no strip click between.
        let (mut rec, mut host, settings) = started_recorder(0);
        click(&mut rec, &mut host, &settings, 5, 0);
        click(&mut rec, &mut host, &settings, 20, 10);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        click(&mut rec, &mut host, &settings, 50, 110);
        let stopped = rec.stop();
        assert_eq!(
            codes(&stopped),
            vec![
                M::LeftButtonDown,
                M::LeftButtonUp,
                M::LeftButtonDown,
                M::LeftButtonUp,
            ]
        );
        let xs: Vec<String> = stopped
            .iter()
            .filter(|cmd| mouse_code(cmd).is_some())
            .map(|cmd| cmd.lock().unwrap().describe()[2].clone())
            .collect();
        assert_eq!(xs, vec!["X = 5", "X = 5", "X = 50", "X = 50"]);

        // Wheel event first, then the strip pause click: the
        // wheel survives alone.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_mouse_wheel(
            5,
            5,
            WheelScroll {
                code: M::Wheel,
                raw_delta: 120,
                units_per_notch: WINDOWS_WHEEL_DELTA,
                use_current_position: false,
            },
            &host,
            &settings,
        );
        click(&mut rec, &mut host, &settings, 20, 10);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        assert_eq!(codes(&rec.stop()), vec![M::Wheel]);
    }

    /// Pausing or stopping before anything genuine was recorded
    /// can leave only the trigger's own delays behind once the
    /// strip click or hotkey chord is trimmed: the wait before
    /// the trigger press and the hold between its halves. Those
    /// delays timed nothing genuine, so keeping them turns a
    /// stop into a lone-delay macro and a resume into a macro
    /// with a spurious leading wait. A delay ahead of genuine
    /// content (a kept key, click, wheel, or move) is real
    /// timing and stays.
    #[test]
    fn pause_trigger_only_delays_do_not_survive_trim() {
        use MouseEventCodes as M;
        let delay = || {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let mouse = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let kb = |vk: i32, event: KeyboardEventType| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: event,
            })
        };
        let names = |cmds: &[SharedCommand]| -> Vec<&'static str> {
            cmds.iter()
                .map(|cmd| cmd.lock().unwrap().command_name())
                .collect()
        };

        // Strip click split by, and preceded by, its delays:
        // nothing at all remains.
        for (mut cmds, want_removed) in [
            (
                vec![delay(), mouse(M::LeftButtonDown), mouse(M::LeftButtonUp)],
                3,
            ),
            (
                vec![
                    delay(),
                    mouse(M::LeftButtonDown),
                    delay(),
                    mouse(M::LeftButtonUp),
                ],
                4,
            ),
            (vec![delay(), mouse(M::LeftButtonDown)], 2),
        ] {
            assert_eq!(
                remove_last_mouse_clicks(&mut cmds, false, true),
                want_removed
            );
            assert!(cmds.is_empty());
        }
        // A delay ahead of a kept wheel or move is genuine timing.
        for mut cmds in [
            vec![
                mouse(M::Wheel),
                delay(),
                mouse(M::LeftButtonDown),
                mouse(M::LeftButtonUp),
            ],
            vec![
                mouse(M::Move),
                delay(),
                mouse(M::LeftButtonDown),
                mouse(M::LeftButtonUp),
            ],
        ] {
            assert_eq!(remove_last_mouse_clicks(&mut cmds, false, true), 2);
            assert_eq!(cmds.len(), 2);
        }
        // Disabled gate: the click and its delay are untouched.
        let mut cmds = vec![delay(), mouse(M::LeftButtonDown), mouse(M::LeftButtonUp)];
        assert_eq!(remove_last_mouse_clicks(&mut cmds, false, false), 0);
        assert_eq!(cmds.len(), 3);

        // Hotkey chord split by, and preceded by, its delays.
        let mut cmds = vec![
            delay(),
            kb(162, KeyboardEventType::KeyDown),
            delay(),
            kb(0x52, KeyboardEventType::KeyDown),
        ];
        assert!(remove_last_key_event(&mut cmds, true));
        assert!(cmds.is_empty());
        // A delay ahead of a genuine key pair stays with it.
        let mut cmds = vec![
            delay(),
            kb(0x41, KeyboardEventType::KeyDown),
            kb(0x41, KeyboardEventType::KeyUp),
            kb(162, KeyboardEventType::KeyDown),
            kb(0x52, KeyboardEventType::KeyDown),
        ];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(names(&cmds), vec!["DELAY", "KEYBOARD", "KEYBOARD"]);

        // End to end, strip Pause after a long wait: resume and
        // record a genuine click — its leading delay measures
        // from the resume, not from the pre-pause wait.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 5_000;
        rec.on_mouse_button(20, 10, M::LeftButtonDown, &host, &settings);
        host.tick_ms = 5_100;
        rec.on_mouse_button(20, 10, M::LeftButtonUp, &host, &settings);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        assert_eq!(rec.command_count(), 0);
        host.tick_ms = 10_000;
        rec.resume(&host);
        host.tick_ms = 10_010;
        rec.on_mouse_button(50, 10, M::LeftButtonDown, &host, &settings);
        host.tick_ms = 10_011;
        rec.on_mouse_button(50, 10, M::LeftButtonUp, &host, &settings);
        let stopped = rec.stop();
        assert_eq!(names(&stopped), vec!["DELAY", "MOUSE", "MOUSE"]);
        assert_eq!(delay_values(&rec), vec![10]);

        // Stopping while paused, or on the strip Stop click
        // alone after a wait, records no lone delay.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 5_000;
        rec.on_mouse_button(20, 10, M::LeftButtonDown, &host, &settings);
        host.tick_ms = 5_100;
        rec.on_mouse_button(20, 10, M::LeftButtonUp, &host, &settings);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        assert!(rec.stop().is_empty());
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 5_000;
        rec.on_mouse_button(20, 10, M::LeftButtonDown, &host, &settings);
        host.tick_ms = 5_100;
        rec.on_mouse_button(20, 10, M::LeftButtonUp, &host, &settings);
        rec.trim_last_mouse_clicks(&host, &settings);
        assert!(rec.stop().is_empty());

        // End to end, hotkey Pause after a long wait: same
        // fresh start on resume, and no lone delay at stop.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 5_000;
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 5_100;
        rec.on_key_event(0x52, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(rec.command_count(), 0);
        host.tick_ms = 10_000;
        rec.resume(&host);
        host.tick_ms = 10_010;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 10_020;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        let stopped = rec.stop();
        assert_eq!(
            names(&stopped),
            vec!["DELAY", "KEYBOARD", "DELAY", "KEYBOARD"]
        );
        assert_eq!(delay_values(&rec), vec![10, 10]);
    }

    /// The hotkey chord's modifier can fall outside the key
    /// trim's tail window when delay/move rows land between
    /// the modifier press and the trigger press (holding the
    /// modifier while the mouse moves). Leaving that modifier
    /// down behind lets pause-held pairing synthesize its
    /// release at stop — and chord every genuine command
    /// recorded after resume in between. A modifier that was
    /// genuinely chorded with a kept key, click, or wheel
    /// event before the trigger must survive, as must a
    /// genuine holder ahead of the chord.
    #[test]
    fn trim_last_key_event_modifier_behind_move_rows() {
        use MouseEventCodes as M;
        let delay = || {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let mouse = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let kb = |vk: i32, event: KeyboardEventType| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: event,
            })
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;
        // Six delay/move pairs: enough rows to push anything
        // ahead of them out of the trim's tail window.
        let moves =
            || -> Vec<SharedCommand> { (0..6).flat_map(|_| [delay(), mouse(M::Move)]).collect() };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };

        // Chord modifier behind the move rows: both halves of
        // the chord go, the moves and their delays stay.
        let mut cmds = vec![kb(162, down)];
        cmds.extend(moves());
        cmds.push(delay());
        cmds.push(kb(0x52, down));
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        assert_eq!(cmds.len(), 13);

        // Two modifiers, one auto-repeated, behind the rows.
        let mut cmds = vec![kb(160, down), kb(162, down), kb(162, down)];
        cmds.extend(moves());
        cmds.push(kb(0x52, down));
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());

        // A completed modifier tap whose release falls inside
        // the window is eaten whole, like a tap fully inside
        // it — never left as an orphan down.
        let mut cmds = vec![kb(162, down)];
        cmds.extend(moves());
        cmds.push(kb(162, up));
        cmds.push(kb(0x52, down));
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());

        // Genuine modifier chorded with a kept key, click, or
        // wheel event ahead of the trigger: the modifier and
        // its partner survive, only the trigger goes.
        let mut cmds = vec![kb(162, down)];
        cmds.extend(moves());
        cmds.extend([kb(0x41, down), kb(0x41, up), kb(0x52, down)]);
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down), (0x41, down), (0x41, up)]);

        let mut cmds = vec![
            kb(162, down),
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
        ];
        cmds.extend(moves());
        cmds.push(kb(0x52, down));
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down)]);

        let mut cmds = vec![kb(162, down), mouse(M::Wheel)];
        cmds.extend(moves());
        cmds.push(kb(0x52, down));
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down)]);

        // Genuine holder ahead of the chord still stands (and
        // pairs at stop); only the chord modifier goes.
        let mut cmds = vec![kb(0x41, down), kb(162, down)];
        cmds.extend(moves());
        cmds.push(kb(0x52, down));
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(0x41, down)]);

        // Disabled gate: chord and modifier are untouched.
        let mut cmds = vec![kb(162, down)];
        cmds.extend(moves());
        cmds.push(kb(0x52, down));
        assert!(!remove_last_key_event(&mut cmds, false));
        assert_eq!(keys(&cmds), vec![(162, down), (0x52, down)]);

        // End to end: hold the chord modifier while the mouse
        // moves, pause, resume, record a genuine key — the
        // genuine key must not play back chorded with the
        // leftover modifier, and no release is synthesized.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event(162, down, &host, &settings);
        for i in 1..=6 {
            host.tick_ms = i * 10;
            rec.on_mouse_move(10 + i as i32, 10, &host, &settings);
        }
        host.tick_ms = 70;
        rec.on_key_event(0x52, down, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(rec.commands()), Vec::new());
        host.tick_ms = 1_000;
        rec.resume(&host);
        host.tick_ms = 1_010;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 1_020;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(keys(&rec.stop()), vec![(0x41, down), (0x41, up)]);

        // Stopping while still paused synthesizes no modifier
        // release; the recorded moves remain.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event(162, down, &host, &settings);
        for i in 1..=6 {
            host.tick_ms = i * 10;
            rec.on_mouse_move(10 + i as i32, 10, &host, &settings);
        }
        host.tick_ms = 70;
        rec.on_key_event(0x52, down, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        let stopped = rec.stop();
        assert_eq!(keys(&stopped), Vec::new());
        assert_eq!(
            stopped.iter().filter_map(mouse_code).count(),
            6,
            "the genuine moves survive"
        );
    }

    /// The trigger chord's main key can itself fall outside the
    /// key trim's tail window when delay/move rows queued after
    /// its press (mouse still moving while the pause/stop is
    /// dispatched) drain ahead of the trim. Leaving it behind
    /// orphans the chord: pause-held pairing synthesizes its
    /// release at stop and the macro plays back a trigger tap.
    /// The same holds for a trigger tap whose release drained
    /// too (only the release is in the window) and for
    /// auto-repeat presses of a held trigger. Genuine content —
    /// a holder, a modifier chorded with a kept key/click/wheel,
    /// a completed tap of the same key ahead of the trigger —
    /// must survive, and a non-input command shields whatever
    /// key event sits ahead of it.
    #[test]
    fn trim_last_key_event_main_key_behind_move_rows() {
        use MouseEventCodes as M;
        let delay = || {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let mouse = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let kb = |vk: i32, event: KeyboardEventType| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: event,
            })
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;
        // Six delay/move pairs: enough rows to push anything
        // ahead of them out of the trim's tail window.
        let moves =
            || -> Vec<SharedCommand> { (0..6).flat_map(|_| [delay(), mouse(M::Move)]).collect() };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };

        // Chord buried behind the move rows, genuine pair ahead
        // of it: both chord halves go, pair and moves stay.
        let mut cmds = vec![kb(0x41, down), kb(0x41, up), kb(162, down), kb(0x52, down)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(0x41, down), (0x41, up)]);
        assert_eq!(cmds.len(), 14);

        // Bare trigger buried behind a click, a wheel tick and
        // the move rows: the key goes, mouse content stays.
        let mut cmds = vec![
            kb(0x52, down),
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            mouse(M::Wheel),
        ];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        assert_eq!(cmds.len(), 15);

        // Trigger tap fully drained: release inside the window,
        // press buried behind the moves — and the same tap
        // entirely inside the window. Neither leaves a press.
        let mut cmds = vec![kb(162, down), kb(0x52, down)];
        cmds.extend(moves());
        cmds.extend([kb(0x52, up), kb(162, up)]);
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        let mut cmds = vec![kb(162, down), kb(0x52, down), kb(0x52, up), kb(162, up)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        // Tap buried whole behind the moves, modifier release
        // included: no half of the chord survives as a tap.
        let mut cmds = vec![kb(162, down), kb(0x52, down), kb(0x52, up), kb(162, up)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        let mut cmds = vec![
            kb(160, down),
            kb(162, down),
            kb(0x52, down),
            kb(0x52, up),
            kb(162, up),
            kb(160, up),
        ];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        // Modifier genuinely chorded with a kept click before
        // the buried trigger, released after it: the modifier
        // press and click survive, trigger and release go.
        let mut cmds = vec![
            kb(162, down),
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            kb(0x52, down),
            kb(162, up),
        ];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down)]);
        assert_eq!(cmds.len(), 15);

        // Held trigger auto-repeats, buried or not: every press
        // of the repeat segment goes, not just the last one.
        let mut cmds = vec![kb(162, down), kb(0x52, down), kb(0x52, down)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        let mut cmds = vec![kb(162, down), kb(0x52, down), kb(0x52, down)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());

        // Completed genuine tap of the same key ahead of the
        // buried trigger: the tap survives whole.
        let mut cmds = vec![kb(0x52, down), kb(0x52, up), kb(162, down), kb(0x52, down)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(0x52, down), (0x52, up)]);

        // Genuine holder and a modifier chorded with a kept
        // click/wheel ahead of the buried trigger: all survive,
        // only the trigger goes.
        let mut cmds = vec![
            kb(0x41, down),
            kb(162, down),
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            mouse(M::Wheel),
            kb(0x52, down),
        ];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(0x41, down), (162, down)]);
        assert_eq!(cmds.len(), 17);

        // A non-input command between the key event and the
        // tail shields it: the buried scan stops there instead
        // of eating a key event it cannot attribute.
        let mut cmds = vec![
            kb(0x52, down),
            shared_cmd(crate::commands::misc::MessageBoxCommand {
                message_text: String::new(),
            }),
        ];
        cmds.extend(moves());
        assert!(!remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(0x52, down)]);

        // Disabled gate: buried chord is untouched.
        let mut cmds = vec![kb(162, down), kb(0x52, down)];
        cmds.extend(moves());
        assert!(!remove_last_key_event(&mut cmds, false));
        assert_eq!(keys(&cmds), vec![(162, down), (0x52, down)]);

        // End to end: trigger press, mouse keeps moving while
        // the pause dispatches, pause + trim, resume, record a
        // genuine pair — no trigger tap is synthesized and the
        // genuine pair is not chorded with a leftover modifier.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 10;
        rec.on_key_event(0x52, down, &host, &settings);
        for i in 1..=6 {
            host.tick_ms = 10 + i * 10;
            rec.on_mouse_move(10 + i as i32, 10, &host, &settings);
        }
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(rec.commands()), Vec::new());
        host.tick_ms = 1_000;
        rec.resume(&host);
        host.tick_ms = 1_010;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 1_020;
        rec.on_key_event(0x41, up, &host, &settings);
        let stopped = rec.stop();
        assert_eq!(keys(&stopped), vec![(0x41, down), (0x41, up)]);
        assert_eq!(
            stopped
                .iter()
                .filter(|cmd| mouse_code(cmd) == Some(M::Move))
                .count(),
            6,
            "the genuine moves survive"
        );
    }

    /// A modifier-only pause/stop trigger (the chord's main
    /// key is itself a modifier, or there is none) has no
    /// main key for the trim to find. When delay/move rows
    /// queued after its press drain ahead of the trim, the
    /// press falls outside the tail window and the buried
    /// main-key scan finds nothing — the modifier down must
    /// still go, or pause-held pairing synthesizes its
    /// release at stop and chords genuine commands recorded
    /// after resume. The same holds for a modifier-only tap
    /// that drained whole. Genuine content survives: a
    /// modifier chorded with a kept click/wheel, a completed
    /// genuine modifier tap ahead of the trigger, and a
    /// modifier shielded by a non-input command.
    #[test]
    fn trim_last_key_event_modifier_only_trigger_behind_move_rows() {
        use MouseEventCodes as M;
        let delay = || {
            shared_cmd(DelayCommand {
                pause_in_milliseconds: 5,
                randomize: false,
                randomize_milliseconds: 0,
            })
        };
        let mouse = |code: MouseEventCodes| {
            shared_cmd(MouseCommand {
                mouse_event_code: code,
                ..Default::default()
            })
        };
        let kb = |vk: i32, event: KeyboardEventType| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: event,
            })
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;
        // Six delay/move pairs: enough rows to push anything
        // ahead of them out of the trim's tail window.
        let moves =
            || -> Vec<SharedCommand> { (0..6).flat_map(|_| [delay(), mouse(M::Move)]).collect() };
        let keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };

        // Modifier-only press buried behind the move rows,
        // genuine click ahead of it: the press goes, the
        // click and the moves stay.
        let mut cmds = vec![
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            kb(162, down),
        ];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        assert_eq!(cmds.len(), 14);

        // Two-modifier chord buried, genuine wheel tick ahead
        // of it: both presses go, the wheel stays.
        let mut cmds = vec![mouse(M::Wheel), kb(162, down), kb(160, down)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());
        assert_eq!(cmds.len(), 13);

        // Genuine modifier chorded with a kept click or wheel
        // tick ahead of the buried trigger press: the genuine
        // modifier and its partner survive, only the trigger
        // press goes.
        let mut cmds = vec![
            kb(162, down),
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            kb(160, down),
        ];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down)]);
        assert_eq!(cmds.len(), 15);

        let mut cmds = vec![kb(162, down), mouse(M::Wheel), kb(160, down)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down)]);

        // Modifier-only tap drained whole and buried: neither
        // half survives as a recorded tap. Interleaved
        // two-modifier and auto-repeat taps go whole too.
        let mut cmds = vec![
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            kb(162, down),
        ];
        cmds.extend(moves());
        cmds.push(kb(162, up));
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());

        let mut cmds = vec![kb(162, down), kb(160, down), kb(160, up), kb(162, up)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());

        let mut cmds = vec![kb(162, down), kb(162, down), kb(162, up)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), Vec::new());

        // Completed genuine modifier tap ahead of the buried
        // trigger tap: the genuine tap survives whole.
        let mut cmds = vec![kb(160, down), kb(160, up), kb(162, down), kb(162, up)];
        cmds.extend(moves());
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(160, down), (160, up)]);

        // Genuine modifier tap chorded with a kept click is
        // not a trigger tap: it survives whole and the trim
        // removes nothing.
        let mut cmds = vec![
            kb(162, down),
            mouse(M::LeftButtonDown),
            mouse(M::LeftButtonUp),
            kb(162, up),
        ];
        cmds.extend(moves());
        assert!(!remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down), (162, up)]);

        // A non-input command shields a modifier press ahead
        // of it, exactly as it shields a main key: the buried
        // scan stops there.
        let mut cmds = vec![
            kb(162, down),
            shared_cmd(crate::commands::misc::MessageBoxCommand {
                message_text: String::new(),
            }),
        ];
        cmds.extend(moves());
        assert!(!remove_last_key_event(&mut cmds, true));
        assert_eq!(keys(&cmds), vec![(162, down)]);

        // Disabled gate: buried modifier-only trigger is
        // untouched.
        let mut cmds = vec![kb(162, down)];
        cmds.extend(moves());
        assert!(!remove_last_key_event(&mut cmds, false));
        assert_eq!(keys(&cmds), vec![(162, down)]);

        // End to end: genuine click, modifier-only pause
        // press, mouse keeps moving while the pause
        // dispatches, pause + trim, resume, record a genuine
        // pair — the pair is not chorded with a leftover
        // modifier and no release is synthesized.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_mouse_button(5, 5, M::LeftButtonDown, &host, &settings);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, M::LeftButtonUp, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(162, down, &host, &settings);
        for i in 1..=6 {
            host.tick_ms = 20 + i * 10;
            rec.on_mouse_move(10 + i as i32, 10, &host, &settings);
        }
        rec.pause();
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(rec.commands()), Vec::new());
        host.tick_ms = 1_000;
        rec.resume(&host);
        host.tick_ms = 1_010;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 1_020;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(keys(&rec.stop()), vec![(0x41, down), (0x41, up)]);
    }

    /// Keyboard analogue of the mouse trim gate: the pause/stop
    /// trim gate must follow the keyboard-recording filter at the
    /// trigger press, not the live one. Toggling
    /// `enable_keyboard_recording` between that press and the trim
    /// either leaves a recorded trigger chord in the macro
    /// (filter turned off) or eats an earlier genuine key event
    /// when the trigger press was filtered out (filter turned
    /// back on). The trigger release is not in the list at trim
    /// time — pause/stop gates it — so the chord tail is the
    /// modifier and main-key presses.
    #[test]
    fn trim_last_key_event_uses_keyboard_gate_at_trigger_press() {
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };
        let genuine_pair = vec![
            (0x41, KeyboardEventType::KeyDown),
            (0x41, KeyboardEventType::KeyUp),
        ];
        let genuine = |rec: &mut Recorder, host: &mut MockHost, settings: &Settings| {
            host.tick_ms = 10;
            rec.on_key_event(0x41, KeyboardEventType::KeyDown, host, settings);
            host.tick_ms = 20;
            rec.on_key_event(0x41, KeyboardEventType::KeyUp, host, settings);
        };

        // Trigger chord recorded, filter turned off before the
        // trim: the chord must still be removed.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        genuine(&mut rec, &mut host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(0x52, KeyboardEventType::KeyDown, &host, &settings);
        settings.enable_keyboard_recording = false;
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(&rec), genuine_pair);

        // Trigger chord filtered out, filter turned back on before
        // the trim: nothing of the trigger was recorded, so the
        // genuine pair must survive untouched.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        genuine(&mut rec, &mut host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 30;
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(0x52, KeyboardEventType::KeyDown, &host, &settings);
        settings.enable_keyboard_recording = true;
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(&rec), genuine_pair);

        // The macOS modifier feed pins the same way: a filtered
        // modifier press must not let the trim eat the genuine
        // pair once the filter turns back on, and a recorded one
        // still trims after the filter turns off.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        genuine(&mut rec, &mut host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 30;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        settings.enable_keyboard_recording = true;
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(&rec), genuine_pair);

        let (mut rec, mut host, mut settings) = started_recorder(0);
        genuine(&mut rec, &mut host, &settings);
        host.tick_ms = 30;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event_macos(0x52, KeyboardEventType::KeyDown, &host, &settings);
        settings.enable_keyboard_recording = false;
        rec.trim_last_key_event(&settings);
        assert_eq!(keys(&rec), genuine_pair);
    }

    // ---- merge modes ----

    fn merge_test_commands() -> (Vec<SharedCommand>, Vec<SharedCommand>) {
        let existing = vec![
            shared_cmd(KeyboardCommand {
                key_code: 1,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            shared_cmd(KeyboardCommand {
                key_code: 2,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            shared_cmd(KeyboardCommand {
                key_code: 3,
                key_event_type: KeyboardEventType::KeyDown,
            }),
        ];
        let recorded = vec![
            shared_cmd(KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyDown,
            }),
            shared_cmd(KeyboardCommand {
                key_code: 66,
                key_event_type: KeyboardEventType::KeyDown,
            }),
        ];
        (existing, recorded)
    }

    #[test]
    fn merge_replace_append_playthenrecord() {
        let (existing, recorded) = merge_test_commands();
        let out = merge_recorded(&existing, recorded.clone(), RecordMergeMode::Replace, &[]);
        assert_eq!(out.commands.len(), 2);
        assert_eq!(out.undo_index, 0);
        assert_eq!(key(&out.commands[0]), (65, KeyboardEventType::KeyDown));

        let (existing, recorded) = merge_test_commands();
        let out = merge_recorded(&existing, recorded.clone(), RecordMergeMode::Append, &[]);
        assert_eq!(out.commands.len(), 5);
        assert_eq!(out.undo_index, 3);

        let (existing, recorded) = merge_test_commands();
        let out = merge_recorded(&existing, recorded, RecordMergeMode::PlayThenRecord, &[]);
        assert_eq!(out.commands.len(), 5);
        assert_eq!(out.undo_index, 3);
    }

    #[test]
    fn merge_insert_at_cursor_and_no_selection_fallback() {
        let (existing, recorded) = merge_test_commands();
        // Insert after first selected index (1) -> at index 2.
        let out = merge_recorded(
            &existing,
            recorded.clone(),
            RecordMergeMode::InsertAtCursor,
            &[1],
        );
        assert_eq!(out.commands.len(), 5);
        assert_eq!(out.undo_index, 2);
        assert_eq!(key(&out.commands[2]), (65, KeyboardEventType::KeyDown));
        assert_eq!(key(&out.commands[4]), (3, KeyboardEventType::KeyDown));

        // No selection -> Replace fallback.
        let (existing, recorded) = merge_test_commands();
        let out = merge_recorded(&existing, recorded, RecordMergeMode::InsertAtCursor, &[]);
        assert_eq!(out.commands.len(), 2);
        assert_eq!(out.undo_index, 0);
    }

    // ---- hook-time accepting gate (R9) ----

    #[test]
    fn accepting_flag_tracks_recording_and_pause() {
        use std::sync::atomic::Ordering;
        let (mut rec, mut host, _settings) = started_recorder(0);
        let gate = rec.accepting_flag();
        assert!(gate.load(Ordering::Acquire));
        rec.pause();
        assert!(!gate.load(Ordering::Acquire));
        host.tick_ms = 10;
        rec.resume(&host);
        assert!(gate.load(Ordering::Acquire));
        rec.stop();
        assert!(!gate.load(Ordering::Acquire));
        // A fresh Recorder starts gated off.
        let rec2 = Recorder::new();
        assert!(!rec2.accepting_flag().load(Ordering::Acquire));
    }

    #[test]
    fn mark_stopped_disarms_without_trimming_then_stop_trims() {
        use std::sync::atomic::Ordering;
        let (mut rec, mut host, settings) = started_recorder(0);
        let gate = rec.accepting_flag();
        host.tick_ms = 5;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        // Trailing DELAYs survive mark_stopped — the trim belongs to stop().
        rec.commands.push(shared_cmd(DelayCommand {
            pause_in_milliseconds: 9,
            randomize: false,
            randomize_milliseconds: 0,
        }));
        rec.mark_stopped();
        assert!(!rec.is_recording());
        assert!(!gate.load(Ordering::Acquire));
        assert_eq!(rec.command_count(), 3); // delay + key + trailing delay
        let out = rec.stop();
        assert_eq!(out.len(), 2); // trailing DELAY trimmed by stop()
        assert!(!gate.load(Ordering::Acquire));
    }

    // ---- hook-channel feeds (`*_at` variants) ----

    #[test]
    fn hook_feed_delays_use_event_time_not_dispatch_time() {
        // MockHost::tick_count is constant, so drain-time sampling would
        // produce zero deltas — the DELAYs below can only come from the
        // event timestamps carried through the hook channel.
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 1000, &host, &settings);
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 1010, &host, &settings);
        assert_eq!(rec.command_count(), 4); // delay+key, delay+key
        assert_eq!(rec.commands()[0].lock().unwrap().command_name(), "DELAY");
        assert_eq!(rec.commands()[2].lock().unwrap().command_name(), "DELAY");
    }

    #[test]
    fn hook_feed_delay_baseline_ignores_dispatch_lag() {
        // Dispatcher lag: events stamped 1000/1010 are only dispatched
        // when the host clock already reads 1100. The DELAY between
        // them is event-to-event (10 ms) — anchoring the baseline at
        // dispatch time would make the second delta negative and drop
        // the DELAY entirely.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 1100;
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 1000, &host, &settings);
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 1010, &host, &settings);
        assert_eq!(rec.command_count(), 4); // delay+key, delay+key
        assert_eq!(rec.commands()[2].lock().unwrap().command_name(), "DELAY");
        assert_eq!(rec.commands()[2].lock().unwrap().describe()[1], "10");
    }

    #[test]
    fn late_input_source_ready_drops_install_latency_delay() {
        // The tap handler is live before `input_source_ready` runs
        // (capture thread starts inside tap install; the ready stamp
        // lands after it returns — seconds later when a consent
        // dialog was involved). An event in that window measured its
        // DELAY from `Recorder::start`, i.e. it recorded the whole
        // install/consent latency as a leading DELAY, and the ready
        // re-stamp then ate the gap to the next event.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 5000, &host, &settings);
        host.tick_ms = 5100;
        rec.input_source_ready(&host);
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 5200, &host, &settings);
        // No leading DELAY; the inter-event gap (200 ms) is intact.
        assert_eq!(rec.command_count(), 3);
        assert_eq!(key(&rec.commands()[0]), (0x41, KeyboardEventType::KeyDown));
        assert_eq!(rec.commands()[1].lock().unwrap().command_name(), "DELAY");
        assert_eq!(rec.commands()[1].lock().unwrap().describe()[1], "200");
        assert_eq!(key(&rec.commands()[2]), (0x42, KeyboardEventType::KeyDown));
    }

    #[test]
    fn hook_feed_records_event_enqueued_before_pause_mark() {
        // C# LL-hook callbacks record synchronously on the hook thread,
        // so an event accepted before the pause hotkey ran is already in
        // the command list when `pause()`+trim execute. The hook-channel
        // feed must NOT re-check `accepts_events` at dispatch time.
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 100, &host, &settings);
        rec.pause();
        // Delivered after the pause mark — still records (it was
        // accepted at enqueue time).
        rec.on_key_event_at(0x52, KeyboardEventType::KeyDown, 110, &host, &settings);
        assert_eq!(rec.command_count(), 4);
        // The pause hotkey's trim then removes the tail key event.
        rec.trim_last_key_event(&settings);
        assert_eq!(rec.command_count(), 3);
        assert_eq!(key(&rec.commands()[1]), (0x41, KeyboardEventType::KeyDown));
        // A DIRECT feed while paused is still gated off.
        rec.on_key_event(0x43, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 3);
    }

    #[test]
    fn hook_feed_stale_event_after_resume_and_restart_is_dropped() {
        // Flush-barrier timeout (dispatcher wedged >2s): an event
        // enqueued before the pause mark can be delivered only AFTER
        // resume — or after stop+start of the next session. The
        // hook feed bypasses `accepts_events`, so without an epoch
        // floor the stale event resurrects into the resumed/new
        // session (the pause/stop chord the trim already removed,
        // or a key from the previous macro). Its pre-segment
        // timestamp identifies it: drop anything stamped before the
        // current segment's start/resume tick.
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 100, &host, &settings);
        rec.pause();
        host.tick_ms = 10_000;
        rec.resume(&host);
        // Stale pre-pause delivery (flush timed out).
        rec.on_key_event_at(0x52, KeyboardEventType::KeyDown, 110, &host, &settings);
        assert_eq!(rec.command_count(), 2, "stale pre-pause event recorded");
        // First real event after resume: DELAY measures from the
        // resume tick (pause duration excluded), not from the
        // pre-pause baseline.
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 10_200, &host, &settings);
        assert_eq!(rec.command_count(), 4);
        assert_eq!(rec.commands()[2].lock().unwrap().describe()[1], "200");
        // Stop, then a late delivery before the next start must not
        // append to the finished list either. (Stop pairs the
        // pause-held A down with a synthesized release, hence 5.)
        let out = rec.stop();
        assert_eq!(out.len(), 5);
        rec.on_key_event_at(0x43, KeyboardEventType::KeyDown, 10_300, &host, &settings);
        assert_eq!(rec.command_count(), 5, "post-stop event appended");
        // Next session: the previous session's queued event (stamped
        // before this start) must not pollute the new macro.
        host.tick_ms = 20_000;
        assert!(rec.start(&host));
        rec.on_key_event_at(0x44, KeyboardEventType::KeyDown, 10_400, &host, &settings);
        assert_eq!(rec.command_count(), 0, "previous-session event recorded");
        rec.on_key_event_at(0x45, KeyboardEventType::KeyDown, 20_100, &host, &settings);
        assert_eq!(rec.command_count(), 2); // delay 100 + key
        assert_eq!(rec.commands()[0].lock().unwrap().describe()[1], "100");
    }

    #[test]
    fn hook_feed_still_honours_settings_gates() {
        let (mut rec, host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 100, &host, &settings);
        assert_eq!(rec.command_count(), 0);
        settings.enable_keyboard_recording = true;
        settings.enable_mouse_recording = false;
        rec.on_mouse_button_at(1, 2, MouseEventCodes::LeftButtonDown, 100, &host, &settings);
        assert_eq!(rec.command_count(), 0);
    }

    /// Toggling a recording filter mid-hold must keep down/up pairs
    /// intact: a press recorded before keyboard recording was
    /// switched off still gets its release recorded (otherwise the
    /// key stays down for every later command at playback), and a
    /// press filtered out while disabled must not leave an orphan
    /// release when recording is switched back on mid-hold. Same
    /// for mouse buttons.
    #[test]
    fn filter_toggle_mid_hold_keeps_down_up_pairs() {
        let (mut rec, mut host, mut settings) = started_recorder(0);

        // Key down recorded, filter off, key up: release still pairs.
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
        let keys: Vec<_> = rec
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().keyboard_key_info())
            .collect();
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp)
            ]
        );

        // Key pressed while filtered, filter on, key up: no orphan.
        host.tick_ms = 30;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 40;
        rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);
        assert!(
            rec.commands()
                .iter()
                .all(|c| c.lock().unwrap().keyboard_key_info().map(|k| k.0) != Some(0x42)),
            "orphan KeyUp for a filtered press recorded"
        );
        // A fresh press/release after the toggle records normally.
        host.tick_ms = 50;
        rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 60;
        rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);
        let keys: Vec<_> = rec
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().keyboard_key_info())
            .filter(|k| k.0 == 0x42)
            .collect();
        assert_eq!(
            keys,
            vec![
                (0x42, KeyboardEventType::KeyDown),
                (0x42, KeyboardEventType::KeyUp)
            ]
        );

        // Mouse: down recorded, filter off, up still pairs.
        host.tick_ms = 70;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 80;
        rec.on_mouse_button(6, 6, MouseEventCodes::LeftButtonUp, &host, &settings);
        // Mouse: pressed while filtered, filter on, up is no orphan.
        host.tick_ms = 90;
        rec.on_mouse_button(7, 7, MouseEventCodes::RightButtonDown, &host, &settings);
        settings.enable_mouse_recording = true;
        host.tick_ms = 100;
        rec.on_mouse_button(8, 8, MouseEventCodes::RightButtonUp, &host, &settings);
        let codes: Vec<_> = rec.commands().iter().filter_map(mouse_code).collect();
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp
            ]
        );
    }

    /// Toggling a recording filter between a modifier press and
    /// its chord partner must not split the chord: a recorded
    /// modifier whose partner was filtered out must not remain as
    /// a bare modifier tap (or an unmatched down at stop), and a
    /// recorded partner whose modifier press was filtered out
    /// must not play back without the modifier. The chord is
    /// recorded whole or not at all, decided by the partner.
    #[test]
    fn filter_toggle_mid_chord_keeps_chord_whole() {
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;

        // Modifier recorded, filter off before the main key: the
        // main key is filtered, so the modifier pair goes too.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier tap left behind");

        // Same split, but the filter is back on before the
        // modifier release.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier tap left behind");

        // Two recorded modifiers, partner filtered: both go.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(160, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 30;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 50;
        rec.on_key_event(160, up, &host, &settings);
        host.tick_ms = 60;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier taps left behind");

        // Modifier filtered, filter on before the main key: the
        // recorded main key gains its modifier down/up pair.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (0x41, down), (0x41, up), (162, up)],
            "main key recorded without its modifier"
        );

        // A recorded partner after the filtered one keeps the
        // modifier: only the filtered partner is missing.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 40;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 50;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 60;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (0x42, down), (0x42, up), (162, up)]
        );

        // An intentional modifier tap with no partner at all is
        // recorded as before.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(162, down), (162, up)]);

        // Stop while a split modifier is still held: no unmatched
        // modifier down at the end of the macro, and the genuine
        // pair before it survives.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 40;
        rec.on_key_event(0x41, down, &host, &settings);
        let stopped = rec.stop();
        let stopped_keys: Vec<_> = stopped.iter().filter_map(keyboard_info).collect();
        assert_eq!(stopped_keys, vec![(0x42, down), (0x42, up)]);

        // Modifier + click splits the same way across the two
        // filters, in both directions.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier tap left behind");
        assert!(rec.commands().iter().all(|c| mouse_code(c).is_none()));

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (162, up)],
            "click recorded without its modifier"
        );
        let codes: Vec<_> = rec.commands().iter().filter_map(mouse_code).collect();
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp
            ]
        );

        // The macOS modifier feed splits and rejoins the same way.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event_macos(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event_macos(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_macos_modifier_event(162, false, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier tap left behind");

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event_macos(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event_macos(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_macos_modifier_event(162, false, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (0x41, down), (0x41, up), (162, up)],
            "main key recorded without its modifier"
        );
    }

    /// Toggling a filter while only a modifier is held, before any
    /// partner arrives: the partner that follows decides the
    /// chord, and a modifier released with no partner at all
    /// keeps its recorded tap or stays unrecorded, matching how
    /// its press was treated. No orphan down or up either way.
    #[test]
    fn filter_toggle_while_only_modifier_held() {
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;

        // Recorded modifier, filter off and back on before the
        // partner: the whole chord records.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (0x41, down), (0x41, up), (162, up)]
        );

        // Filtered modifier, filter on before the partner, and
        // the modifier released before the partner: still whole.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(162, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (0x41, down), (162, up), (0x41, up)]
        );

        // No partner at all: a recorded modifier tap survives a
        // toggle off (and off/on) before its release, and a
        // filtered modifier released after toggling on leaves
        // no orphan release.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(164, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(164, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(164, down), (164, up)]);

        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(164, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(164, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(164, down), (164, up)]);

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(164, down, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(164, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "orphan modifier release recorded");
    }

    /// A chord made only of modifiers splits the same way when a
    /// filter toggles between them: the second modifier is the
    /// partner, so the chord records whole or not at all instead
    /// of leaving the first modifier as a bare tap or the second
    /// without the first.
    #[test]
    fn filter_toggle_modifier_only_chord_keeps_whole() {
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;

        // First modifier recorded, second filtered out: no bare
        // tap of the first remains.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(164, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(160, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(160, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(164, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier tap left behind");

        // First modifier filtered out, second recorded: the
        // recorded modifier gains the first one's down/up pair.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(160, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(160, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (160, down), (160, up), (162, up)],
            "modifier recorded without its chord partner modifier"
        );

        // Stop while both are still held and the second was
        // filtered: no unmatched first-modifier down ends the
        // macro, and the genuine pair before it survives.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 40;
        rec.on_key_event(160, down, &host, &settings);
        let stopped = rec.stop();
        let stopped_keys: Vec<_> = stopped.iter().filter_map(keyboard_info).collect();
        assert_eq!(stopped_keys, vec![(0x42, down), (0x42, up)]);

        // A recorded modifier partner after a filtered main key
        // keeps the held modifier, like a recorded main key does.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 40;
        rec.on_key_event(160, down, &host, &settings);
        host.tick_ms = 50;
        rec.on_key_event(160, up, &host, &settings);
        host.tick_ms = 60;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (160, down), (160, up), (162, up)]
        );

        // Both modifiers recorded, then the main key filtered:
        // the whole chord goes, neither modifier remains.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(160, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 30;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 50;
        rec.on_key_event(160, up, &host, &settings);
        host.tick_ms = 60;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare modifier taps left behind");

        // Auto-repeat of the same modifier across the toggle is
        // not a partner: a recorded tap stays a tap, and a
        // filtered press followed by a recorded repeat records
        // exactly one down.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(164, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(164, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(164, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(164, down), (164, up)]);

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(162, down), (162, up)]);

        // The macOS modifier feed splits and rejoins the same way.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_macos_modifier_event(160, true, &host, &settings);
        host.tick_ms = 30;
        rec.on_macos_modifier_event(160, false, &host, &settings);
        host.tick_ms = 40;
        rec.on_macos_modifier_event(162, false, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (160, down), (160, up), (162, up)],
            "modifier recorded without its chord partner modifier"
        );
    }

    /// The Win/Command keys (VK 91/92) are chord modifiers too:
    /// toggling a filter between their press and the partner
    /// must keep the chord whole, not leave a bare Win/Command
    /// tap or a partner recorded without it.
    #[test]
    fn filter_toggle_win_cmd_chord_keeps_whole() {
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;

        // Win recorded, partner filtered out: no bare Win tap.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(91, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(91, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare Win tap left behind");

        // Win filtered out, partner recorded: the partner gains
        // the Win down/up pair.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(91, down, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(91, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(91, down), (0x41, down), (0x41, up), (91, up)],
            "main key recorded without its Win modifier"
        );

        // Same split across the mouse filter, in both directions.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(91, down, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(91, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare Win tap left behind");

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_key_event(92, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_key_event(92, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(92, down), (92, up)],
            "click recorded without its Win modifier"
        );

        // The macOS Command feed splits and rejoins the same way.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_macos_modifier_event(91, true, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event_macos(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event_macos(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_macos_modifier_event(91, false, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare Command tap left behind");

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_macos_modifier_event(92, true, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 20;
        rec.on_key_event_macos(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event_macos(0x41, up, &host, &settings);
        host.tick_ms = 40;
        rec.on_macos_modifier_event(92, false, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(92, down), (0x41, down), (0x41, up), (92, up)],
            "main key recorded without its Command modifier"
        );

        // An intentional Win tap with no partner is unchanged.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(91, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(91, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(91, down), (91, up)]);
    }

    /// The generic Shift/Ctrl/Alt keys (VK 16/17/18) are chord
    /// modifiers too. Physical capture maps to the sided VKs
    /// (160-165) on every backend, but the Windows low-level hook
    /// forwards VKs verbatim, injected events included: a macro
    /// holding `ControlKey`/`Menu` (VK 17/18, sent verbatim at
    /// playback) played back mid-recording, or any other app
    /// injecting a generic modifier, feeds 16/17/18 straight into
    /// the recorder. Toggling a filter between their press and
    /// the partner must keep the chord whole, not leave a bare
    /// generic-modifier tap or a partner recorded without it.
    #[test]
    fn filter_toggle_generic_modifier_chord_keeps_whole() {
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;

        for generic in [16, 17, 18] {
            // Generic modifier recorded, partner filtered out:
            // no bare tap.
            let (mut rec, mut host, mut settings) = started_recorder(0);
            host.tick_ms = 10;
            rec.on_key_event(generic, down, &host, &settings);
            settings.enable_keyboard_recording = false;
            host.tick_ms = 20;
            rec.on_key_event(0x41, down, &host, &settings);
            host.tick_ms = 30;
            rec.on_key_event(0x41, up, &host, &settings);
            host.tick_ms = 40;
            rec.on_key_event(generic, up, &host, &settings);
            assert_eq!(
                keys(&rec),
                vec![],
                "bare generic modifier {generic} tap left behind"
            );

            // Generic modifier filtered out, partner recorded:
            // the partner gains the modifier down/up pair.
            let (mut rec, mut host, mut settings) = started_recorder(0);
            settings.enable_keyboard_recording = false;
            host.tick_ms = 10;
            rec.on_key_event(generic, down, &host, &settings);
            settings.enable_keyboard_recording = true;
            host.tick_ms = 20;
            rec.on_key_event(0x41, down, &host, &settings);
            host.tick_ms = 30;
            rec.on_key_event(0x41, up, &host, &settings);
            host.tick_ms = 40;
            rec.on_key_event(generic, up, &host, &settings);
            assert_eq!(
                keys(&rec),
                vec![(generic, down), (0x41, down), (0x41, up), (generic, up)],
                "main key recorded without its generic modifier {generic}"
            );

            // Modifier-only chord, generic first: the sided
            // partner filtered out leaves no bare generic tap.
            let (mut rec, mut host, mut settings) = started_recorder(0);
            host.tick_ms = 10;
            rec.on_key_event(generic, down, &host, &settings);
            settings.enable_keyboard_recording = false;
            host.tick_ms = 20;
            rec.on_key_event(162, down, &host, &settings);
            host.tick_ms = 30;
            rec.on_key_event(162, up, &host, &settings);
            host.tick_ms = 40;
            rec.on_key_event(generic, up, &host, &settings);
            assert_eq!(
                keys(&rec),
                vec![],
                "bare generic modifier {generic} tap left behind"
            );

            // Modifier-only chord, generic filtered out first:
            // the recorded sided partner gains the generic down.
            let (mut rec, mut host, mut settings) = started_recorder(0);
            settings.enable_keyboard_recording = false;
            host.tick_ms = 10;
            rec.on_key_event(generic, down, &host, &settings);
            settings.enable_keyboard_recording = true;
            host.tick_ms = 20;
            rec.on_key_event(162, down, &host, &settings);
            host.tick_ms = 30;
            rec.on_key_event(162, up, &host, &settings);
            host.tick_ms = 40;
            rec.on_key_event(generic, up, &host, &settings);
            assert_eq!(
                keys(&rec),
                vec![(generic, down), (162, down), (162, up), (generic, up)],
                "sided modifier recorded without generic partner {generic}"
            );

            // An intentional generic tap with no partner is
            // unchanged, including across the toggle and with
            // auto-repeat crossing it.
            let (mut rec, mut host, mut settings) = started_recorder(0);
            host.tick_ms = 10;
            rec.on_key_event(generic, down, &host, &settings);
            settings.enable_keyboard_recording = false;
            host.tick_ms = 20;
            rec.on_key_event(generic, down, &host, &settings);
            host.tick_ms = 30;
            rec.on_key_event(generic, up, &host, &settings);
            assert_eq!(keys(&rec), vec![(generic, down), (generic, up)]);
        }

        // Same split across the mouse filter, in both directions
        // (generic Alt arrives as a sys key on Windows).
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_sys_key_event(18, down, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_sys_key_event(18, up, &host, &settings);
        assert_eq!(keys(&rec), vec![], "bare generic Alt tap left behind");

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 10;
        rec.on_sys_key_event(18, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_sys_key_event(18, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(18, down), (18, up)],
            "click recorded without its generic Alt modifier"
        );
    }

    /// Toggling `invert_mouse_buttons` (or the OS button swap)
    /// mid-hold must not skew the stored side: the release pairs
    /// with the side the press was stored as, not the side the
    /// live settings would store it as now. Otherwise playback
    /// leaves the pressed button down and fires a stray release
    /// of the other button — and combined with the mouse filter
    /// toggling off, the release was dropped entirely, or a
    /// filtered press released as the other button's up.
    #[test]
    fn invert_toggle_mid_hold_keeps_stored_side() {
        let codes = |rec: &Recorder| -> Vec<MouseEventCodes> {
            rec.commands().iter().filter_map(mouse_code).collect()
        };

        // Invert off -> on mid-hold, no filter; the next pair then
        // records under the new setting (the pin does not stick).
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.invert_mouse_buttons = true;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp,
            ]
        );

        // Invert on -> off mid-hold.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.invert_mouse_buttons = true;
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonDown, &host, &settings);
        settings.invert_mouse_buttons = false;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // Invert + filter both toggle mid-hold: the recorded press
        // still gets its (pinned-side) release despite the filter,
        // and a press filtered out under one invert setting does
        // not orphan under the other.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.enable_mouse_recording = false;
        settings.invert_mouse_buttons = true;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(7, 7, MouseEventCodes::RightButtonDown, &host, &settings);
        settings.enable_mouse_recording = true;
        settings.invert_mouse_buttons = false;
        host.tick_ms = 40;
        rec.on_mouse_button(7, 7, MouseEventCodes::RightButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // A filtered press must not release a different button that
        // is still held: its up, re-sided by the invert toggle,
        // used to pair with the other button's recorded press.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonDown, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 20;
        rec.on_mouse_button(7, 7, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.enable_mouse_recording = true;
        settings.invert_mouse_buttons = true;
        host.tick_ms = 30;
        rec.on_mouse_button(7, 7, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp,
            ]
        );

        // The OS button swap toggling mid-hold pins the same way.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.buttons_swapped = true;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // Held through pause/resume with invert toggled meanwhile:
        // the release still pairs instead of dropping as an orphan.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        settings.invert_mouse_buttons = true;
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // Double-click press (raw 515) and wheel are not re-sided,
        // and the release after a double-click keeps the side from
        // the double-click even if invert toggles (and a wheel
        // event lands) in between. Middle button likewise.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::Other(515), &host, &settings);
        settings.invert_mouse_buttons = true;
        host.tick_ms = 40;
        rec.on_mouse_wheel(
            5,
            5,
            WheelScroll {
                code: MouseEventCodes::Wheel,
                raw_delta: 120,
                units_per_notch: WINDOWS_WHEEL_DELTA,
                use_current_position: false,
            },
            &host,
            &settings,
        );
        host.tick_ms = 50;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 60;
        rec.on_mouse_button(5, 5, MouseEventCodes::MiddleButtonDown, &host, &settings);
        settings.invert_mouse_buttons = false;
        host.tick_ms = 70;
        rec.on_mouse_button(5, 5, MouseEventCodes::MiddleButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::Other(515),
                MouseEventCodes::Wheel,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::MiddleButtonDown,
                MouseEventCodes::MiddleButtonUp,
            ]
        );

        // A double-click press filtered out mid-pair leaves no
        // orphan release when the filter comes back on.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::Other(515), &host, &settings);
        settings.enable_mouse_recording = true;
        host.tick_ms = 40;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );
    }

    /// An event captured before the input source reported ready but
    /// delivered after it (async capture queue) keeps its real gap
    /// to the previous event: the ready floor exists to stop the
    /// baseline rewinding below the ready stamp when the list was
    /// empty, not to inflate a pre-ready inter-event gap up to the
    /// ready stamp.
    #[test]
    fn pre_ready_event_delivered_after_ready_keeps_real_gap() {
        let (mut rec, mut host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 5000, &host, &settings);
        host.tick_ms = 5100;
        rec.input_source_ready(&host);
        // Captured at 5050, delivered only now: real gap is 50 ms.
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 5050, &host, &settings);
        assert_eq!(delay_values(&rec), vec![50]);
        // And the baseline did not rewind: the next gap measures
        // from 5050, not from the ready stamp.
        rec.on_key_event_at(0x43, KeyboardEventType::KeyDown, 5200, &host, &settings);
        assert_eq!(delay_values(&rec), vec![50, 150]);
    }

    /// `resume`/`pause` outside a live session must not resurrect
    /// one: a stray resume after stop (or before any start) used to
    /// re-arm `just_resumed`/the epoch floor on a dead recorder, and
    /// a hook-feed event stamped after it recorded into the finished
    /// (or never-started) list. Stop also clears `paused` so a
    /// stop-while-paused recorder does not report paused forever.
    #[test]
    fn resume_and_pause_outside_session_do_not_resurrect_it() {
        let mut host = MockHost::new();
        let settings = Settings::default();

        // Never started.
        let mut rec = Recorder::new();
        host.tick_ms = 100;
        rec.resume(&host);
        rec.pause();
        assert!(!rec.is_recording());
        assert!(!rec.is_paused());
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 200, &host, &settings);
        assert_eq!(rec.command_count(), 0);

        // Stopped while paused, then a stray resume.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        let out = rec.stop();
        // Delay + A down + synthesized A release (pause-held
        // holder paired at stop).
        assert_eq!(out.len(), 3);
        assert!(!rec.is_paused(), "stop-while-paused still reports paused");
        host.tick_ms = 100;
        rec.resume(&host);
        rec.pause();
        assert!(!rec.is_paused());
        rec.on_key_event_at(0x42, KeyboardEventType::KeyDown, 200, &host, &settings);
        assert_eq!(rec.command_count(), 3, "post-stop resume reopened the feed");
    }

    // ---- macOS bookkeeping paths ----

    /// `MacInputRecorder.OnEvent` keyUp arm: the empty-list/
    /// `justResumed` skip CLEARS `_justResumed` (the Windows SysHook
    /// path leaves it set until a real event lands — see
    /// `repeated_keyups_stay_suppressed_until_next_keydown`). So only
    /// the FIRST keyup after resume drops; the next one records.
    #[test]
    fn macos_key_event_clears_just_resumed_on_skipped_keyup() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), 2); // delay + keydown
        rec.pause();
        host.tick_ms = 20;
        rec.resume(&host);
        assert!(rec.just_resumed);
        // Skipped keyup: nothing recorded AND just_resumed cleared —
        // the skipped event returns before `add_delay`, so the delay
        // clock still measures from the resume tick (20).
        host.tick_ms = 30;
        rec.on_key_event_macos(0x42, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(rec.command_count(), 2);
        assert!(!rec.just_resumed);
        // Next keyup is no longer suppressed (list non-empty, flag
        // clear): DELAY measured 40-20=20, then the keyup.
        host.tick_ms = 40;
        rec.on_key_event_macos(0x42, KeyboardEventType::KeyUp, &host, &settings);
        assert_eq!(rec.command_count(), 4);
        assert_eq!(rec.commands()[2].lock().unwrap().command_name(), "DELAY");
        assert_eq!(rec.commands()[3].lock().unwrap().command_name(), "KEYBOARD");
    }

    /// `vk == 0` path (`on_macos_unmapped_key`): C# clears
    /// `_justResumed` for keyDown/flagsChanged BEFORE the `vk == 0`
    /// early return, and inside the keyUp skip arm — with NO command
    /// and NO delay (the `AddDelay` sits after the return, so the delay
    /// clock is untouched too).
    #[test]
    fn macos_unmapped_key_only_does_just_resumed_bookkeeping() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.resume(&host);
        assert!(rec.just_resumed);
        let before = rec.command_count();

        // key_up = false (keyDown / flagsChanged): unconditional clear.
        host.tick_ms = 30;
        rec.on_macos_unmapped_key(false, &host, &settings);
        assert!(!rec.just_resumed);
        assert_eq!(rec.command_count(), before);

        // No delay was recorded: the next real event measures its delta
        // from the last RECORDED event (the resume tick, 20) — not from
        // the unmapped key's tick (30). tick 50 -> DELAY 30.
        host.tick_ms = 50;
        rec.on_key_event_macos(0x42, KeyboardEventType::KeyDown, &host, &settings);
        assert_eq!(rec.command_count(), before + 2);
        assert_eq!(rec.commands()[before].lock().unwrap().describe()[1], "30");

        // key_up = true: clears just_resumed when it is set (the
        // `just_resumed || commands.is_empty()` arm) — still no command.
        rec.pause();
        host.tick_ms = 60;
        rec.resume(&host);
        assert!(rec.just_resumed);
        host.tick_ms = 70;
        rec.on_macos_unmapped_key(true, &host, &settings);
        assert!(!rec.just_resumed);
        assert_eq!(rec.command_count(), before + 2);

        // The settings gate applies like every other feed.
        settings.enable_keyboard_recording = false;
        rec.pause();
        host.tick_ms = 80;
        rec.resume(&host);
        assert!(rec.just_resumed);
        host.tick_ms = 90;
        rec.on_macos_unmapped_key(false, &host, &settings);
        assert!(rec.just_resumed); // gated off -> bookkeeping untouched
        assert_eq!(rec.command_count(), before + 2);
    }

    /// `flagsChanged` (case 12): `RecordModifier` runs UNCONDITIONALLY —
    /// a modifier press/release is always recorded, even as the first
    /// event after resume or while the list is still empty (the keyup
    /// suppression only wraps the key-event arms).
    #[test]
    fn macos_modifier_event_records_even_when_just_resumed() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        rec.pause();
        host.tick_ms = 10;
        rec.resume(&host);
        assert!(rec.just_resumed);
        assert_eq!(rec.command_count(), 0);

        // Modifier DOWN as the very first event after resume: recorded
        // (delay + key), just_resumed cleared.
        host.tick_ms = 20;
        rec.on_macos_modifier_event(0xA0, true, &host, &settings); // LSHIFT
        assert!(!rec.just_resumed);
        assert_eq!(rec.command_count(), 2);
        assert_eq!(key(&rec.commands()[1]), (0xA0, KeyboardEventType::KeyDown));

        // Modifier UP right after another resume is NOT suppressed
        // either — only key-event KeyUps get the skip.
        rec.pause();
        host.tick_ms = 30;
        rec.resume(&host);
        host.tick_ms = 40;
        rec.on_macos_modifier_event(0xA0, false, &host, &settings);
        assert_eq!(rec.command_count(), 4);
        assert_eq!(key(&rec.commands()[3]), (0xA0, KeyboardEventType::KeyUp));

        // `enable_keyboard_recording = false` gates it like the key paths.
        settings.enable_keyboard_recording = false;
        host.tick_ms = 50;
        rec.on_macos_modifier_event(0xA1, true, &host, &settings);
        assert_eq!(rec.command_count(), 4);
    }

    /// Extreme coordinates from a misbehaving backend must saturate, not
    /// overflow-panic (debug) or wrap to the opposite screen edge
    /// (release): offsets mode subtracts the previous point and
    /// foreground-relative mode subtracts the rect origin.
    #[test]
    fn extreme_coordinates_saturate_instead_of_overflowing() {
        let host = MockHost::new();
        let settings = Settings {
            record_mouse_offsets: true,
            ..Default::default()
        };
        let mut mouse = RecordingMouse::new();
        mouse.create(
            i32::MIN,
            i32::MAX,
            MouseEventCodes::Move,
            0,
            &host,
            &settings,
        );
        let cmd = mouse.create(
            i32::MAX,
            i32::MIN,
            MouseEventCodes::Move,
            0,
            &host,
            &settings,
        );
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (i32::MAX, i32::MIN));

        let mut host = MockHost::new();
        host.foreground_rect = Some(Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX));
        let settings = Settings {
            record_relative_mouse_coords: true,
            ..Default::default()
        };
        let mut mouse = RecordingMouse::new();
        let cmd = mouse.create(
            i32::MAX,
            i32::MAX,
            MouseEventCodes::Move,
            0,
            &host,
            &settings,
        );
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (i32::MAX, i32::MAX));
    }

    /// A zero (or sign-flipping) `units_per_notch` from a platform
    /// backend must not panic the recording thread mid-session.
    #[test]
    fn wheel_delta_units_survives_degenerate_notch_scale() {
        assert_eq!(wheel_delta_units(240, 0), 0);
        assert_eq!(wheel_delta_units(i32::MIN, -1), i32::MAX);
    }

    /// A stale/huge selected index must clamp to append, not overflow;
    /// and a long recording inserted at the cursor keeps its order.
    #[test]
    fn merge_insert_at_cursor_clamps_huge_selection() {
        let (existing, recorded) = merge_test_commands();
        let out = merge_recorded(
            &existing,
            recorded,
            RecordMergeMode::InsertAtCursor,
            &[usize::MAX],
        );
        assert_eq!(out.commands.len(), 5);
        assert_eq!(out.undo_index, 3);
        assert_eq!(key(&out.commands[3]), (65, KeyboardEventType::KeyDown));
        assert_eq!(key(&out.commands[4]), (66, KeyboardEventType::KeyDown));
    }
    // ---- capture-fidelity pins (synthetic event streams) ----

    fn lines(rec: &Recorder) -> Vec<String> {
        rec.commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect()
    }

    /// A double-click is two ordinary down/up pairs: even at 1 ms
    /// spacing (no DELAY is inserted at that gap) neither pair is
    /// merged or dropped, and each event keeps its own position —
    /// a slight drift between the clicks survives verbatim.
    #[test]
    fn fast_double_click_keeps_both_pairs_and_positions() {
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_mouse_button_at(
            100,
            200,
            MouseEventCodes::LeftButtonDown,
            100,
            &host,
            &settings,
        );
        rec.on_mouse_button_at(
            100,
            200,
            MouseEventCodes::LeftButtonUp,
            101,
            &host,
            &settings,
        );
        rec.on_mouse_button_at(
            103,
            198,
            MouseEventCodes::LeftButtonDown,
            102,
            &host,
            &settings,
        );
        rec.on_mouse_button_at(
            103,
            198,
            MouseEventCodes::LeftButtonUp,
            103,
            &host,
            &settings,
        );
        assert_eq!(
            lines(&rec),
            vec![
                "DELAY : 100",
                "Mouse : 100 : 200 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : 100 : 200 : LeftButtonUp : 0 : 0 : 0",
                "Mouse : 103 : 198 : LeftButtonDown : 0 : 0 : 0",
                "Mouse : 103 : 198 : LeftButtonUp : 0 : 0 : 0",
            ]
        );
    }

    /// Holding a key: the platform repeat stream is repeated
    /// KeyDowns with no intervening KeyUp, and every repeat records
    /// with its own inter-repeat DELAY, closed by the single KeyUp.
    #[test]
    fn held_key_auto_repeat_records_each_down() {
        let (mut rec, host, settings) = started_recorder(0);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 10, &host, &settings);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 510, &host, &settings);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 540, &host, &settings);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyDown, 570, &host, &settings);
        rec.on_key_event_at(0x41, KeyboardEventType::KeyUp, 600, &host, &settings);
        let keys: Vec<(i32, KeyboardEventType)> = rec
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().keyboard_key_info())
            .collect();
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );
        assert_eq!(delay_values(&rec), vec![10, 500, 30, 30, 30]);
    }

    /// Modifier-only gestures record as plain down/up pairs, and
    /// overlapping left/right variants keep their exact press and
    /// release order (releasing one side does not close the other).
    #[test]
    fn modifier_only_overlapping_press_release_order() {
        let (mut rec, mut host, settings) = started_recorder(0);
        for (tick, vk, event) in [
            (10, 0xA0, KeyboardEventType::KeyDown), // LSHIFT
            (20, 0xA1, KeyboardEventType::KeyDown), // RSHIFT
            (30, 0xA0, KeyboardEventType::KeyUp),
            (40, 0xA1, KeyboardEventType::KeyUp),
        ] {
            host.tick_ms = tick;
            rec.on_key_event(vk, event, &host, &settings);
        }
        let keys: Vec<(i32, KeyboardEventType)> = rec
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().keyboard_key_info())
            .collect();
        assert_eq!(
            keys,
            vec![
                (0xA0, KeyboardEventType::KeyDown),
                (0xA1, KeyboardEventType::KeyDown),
                (0xA0, KeyboardEventType::KeyUp),
                (0xA1, KeyboardEventType::KeyUp),
            ]
        );
    }

    /// A monitor left of / above the primary has negative
    /// coordinates: absolute recording keeps them verbatim, and
    /// foreground-relative recording subtracts a negative rect
    /// origin instead of clamping to zero.
    #[test]
    fn negative_monitor_coordinates_absolute_and_relative() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(
            -1920,
            -1080,
            MouseEventCodes::LeftButtonDown,
            &host,
            &settings,
        );
        host.tick_ms = 20;
        rec.on_mouse_button(-1, -1, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "DELAY : 10",
                "Mouse : -1920 : -1080 : LeftButtonDown : 0 : 0 : 0",
                "DELAY : 10",
                "Mouse : -1 : -1 : LeftButtonUp : 0 : 0 : 0",
            ]
        );

        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_relative_mouse_coords = true;
        host.foreground_rect = Some(Rect::new(-1920, -1080, -1, -1));
        host.tick_ms = 10;
        rec.on_mouse_button(
            -1000,
            -500,
            MouseEventCodes::LeftButtonDown,
            &host,
            &settings,
        );
        assert_eq!(
            lines(&rec),
            vec![
                "DELAY : 10",
                "Mouse : R920 : R580 : LeftButtonDown : 0 : 0 : 0",
            ]
        );
    }

    /// With move recording off, a drag still ends at the real
    /// endpoint: the button-up carries the final position, so
    /// playback presses at the start point and releases at the
    /// drop point with nothing in between.
    #[test]
    fn drag_endpoint_kept_when_moves_not_recorded() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.record_mouse_moves = false;
        host.tick_ms = 10;
        rec.on_mouse_button(0, 0, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_move(-150, -100, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_move(-300, -200, &host, &settings);
        host.tick_ms = 40;
        rec.on_mouse_button(-300, -200, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "DELAY : 10",
                "Mouse : 0 : 0 : LeftButtonDown : 0 : 0 : 0",
                "DELAY : 30",
                "Mouse : -300 : -200 : LeftButtonUp : 0 : 0 : 0",
            ]
        );
    }

    /// Wheel direction and magnitude: multi-notch deltas keep
    /// their sign and count on both axes (positive = up/right,
    /// negative = down/left), at the cursor position.
    #[test]
    fn wheel_direction_multi_notch_and_horizontal_negative() {
        let (mut rec, mut host, settings) = started_recorder(0);
        let scroll = |code, raw_delta| WheelScroll {
            code,
            raw_delta,
            units_per_notch: WINDOWS_WHEEL_DELTA,
            use_current_position: false,
        };
        host.tick_ms = 10;
        rec.on_mouse_wheel(7, 8, scroll(MouseEventCodes::Wheel, 240), &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_wheel(7, 8, scroll(MouseEventCodes::Wheel, -360), &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_wheel(
            7,
            8,
            scroll(MouseEventCodes::HorizontalWheel, -120),
            &host,
            &settings,
        );
        assert_eq!(
            lines(&rec),
            vec![
                "DELAY : 10",
                "Mouse : 7 : 8 : Wheel : 2 : 0 : 0",
                "DELAY : 10",
                "Mouse : 7 : 8 : Wheel : -3 : 0 : 0",
                "DELAY : 10",
                "Mouse : 7 : 8 : HorizontalWheel : -1 : 0 : 0",
            ]
        );
    }

    /// macOS scroll deltas are in lines (3 per notch) and a slow
    /// trackpad gesture arrives as many 1-line events. Rounding
    /// each event on its own recorded a zero-delta wheel command
    /// per event and lost the whole gesture; the remainder must
    /// carry between events (per axis) so the recorded total
    /// tracks the scrolled total, and a sub-notch remainder must
    /// not leak across a pause or a mouse-recording filter-off
    /// period into an unrelated later gesture.
    #[test]
    fn macos_scroll_sub_notch_deltas_accumulate_without_zero_wheel() {
        let (mut rec, mut host, mut settings) = started_recorder(0);
        // Three 1-line steps = one notch, recorded once — and the
        // steps that emit nothing record no command and no delay,
        // so the notch's DELAY spans the whole gesture.
        for tick in [10, 20, 30] {
            host.tick_ms = tick;
            rec.on_macos_scroll(1, 0, &host, &settings);
        }
        assert_eq!(
            lines(&rec),
            vec!["DELAY : 20", "Mouse : 0 : 0 : Wheel : 1 : 1 : 0",]
        );
        // A single 2-line step still rounds to one notch (the
        // pre-accumulation behaviour), and the carried -1 then
        // unwinds against the next 2-line step instead of
        // inflating it to a second notch.
        host.tick_ms = 40;
        rec.on_macos_scroll(2, 0, &host, &settings);
        host.tick_ms = 50;
        rec.on_macos_scroll(2, 0, &host, &settings);
        // Horizontal axis accumulates independently, sign intact.
        host.tick_ms = 60;
        rec.on_macos_scroll(0, -1, &host, &settings);
        host.tick_ms = 70;
        rec.on_macos_scroll(0, -1, &host, &settings);
        assert_eq!(
            lines(&rec),
            vec![
                "DELAY : 20",
                "Mouse : 0 : 0 : Wheel : 1 : 1 : 0",
                "DELAY : 20",
                "Mouse : 0 : 0 : Wheel : 1 : 1 : 0",
                "DELAY : 30",
                "Mouse : 0 : 0 : HorizontalWheel : -1 : 1 : 0",
            ]
        );
        // Pause drops the carried remainder: 1 line before the
        // pause plus 1 after resume is not a notch.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_macos_scroll(1, 0, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_macos_scroll(1, 0, &host, &settings);
        rec.resume(&host);
        host.tick_ms = 30;
        rec.on_macos_scroll(1, 0, &host, &settings);
        assert_eq!(rec.command_count(), 0);
        // Same for the mouse-recording filter: scroll while it is
        // off neither records nor accumulates, and turning it off
        // drops the remainder carried from before.
        settings.enable_mouse_recording = false;
        host.tick_ms = 40;
        rec.on_macos_scroll(1, 0, &host, &settings);
        settings.enable_mouse_recording = true;
        host.tick_ms = 50;
        rec.on_macos_scroll(1, 0, &host, &settings);
        assert_eq!(rec.command_count(), 0);
    }

    /// A button held as a chord holder when the pause hotkey
    /// lands, then released during the pause, must not leave an
    /// unmatched down that turns the next click after resume
    /// into a drag: a fresh press of a button whose recorded
    /// press is still unmatched proves the release happened
    /// unrecorded (a held button cannot be pressed again), so
    /// the missing release is synthesized before the new press.
    /// The mirror split-modifier mark must likewise not survive
    /// a resume and eat a genuine modifier tap after it.
    #[test]
    fn holder_released_during_pause_does_not_orphan_or_eat_next_press() {
        let codes = |rec: &Recorder| -> Vec<MouseEventCodes> {
            rec.commands().iter().filter_map(mouse_code).collect()
        };
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;

        // Mouse holder + pause hotkey: trim removes the hotkey
        // chord, the holder is released while paused (gated,
        // unrecorded), and the first click after resume must
        // pair the holder down before pressing again.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x50, down, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        // Released during the pause: never reaches the list.
        host.tick_ms = 40;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(50, 50, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 120;
        rec.on_mouse_button(50, 50, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ],
            "holder down left unmatched across pause/resume"
        );

        // Split modifier released during the pause: the stale
        // split mark must not eat the next genuine tap.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.enable_mouse_recording = true;
        rec.pause();
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(162, up, &host, &settings);
        let keys: Vec<_> = rec.commands().iter().filter_map(keyboard_info).collect();
        // Only the genuine tap remains: the split down was
        // dropped at resume and the tap was not eaten with it.
        assert_eq!(
            keys,
            vec![(162, down), (162, up)],
            "stale split mark ate the genuine tap after resume"
        );

        // Pins: the surrounding holder/filter/trim combinations
        // already pair correctly and must stay that way.
        // Opposite-button holder + pause click: the trim eats
        // only the trigger pair, the holder still pairs after.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(50, 50, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(50, 50, MouseEventCodes::LeftButtonUp, &host, &settings);
        rec.pause();
        rec.trim_last_mouse_clicks(&host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonUp, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp
            ]
        );

        // Mouse holder + key partner filtered out, and key
        // holder + click partner filtered out: both holders
        // still pair, no orphan on either side.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 40;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 50;
        rec.on_key_event(0x42, down, &host, &settings);
        settings.enable_mouse_recording = false;
        host.tick_ms = 60;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 70;
        rec.on_mouse_button(9, 9, MouseEventCodes::LeftButtonUp, &host, &settings);
        settings.enable_mouse_recording = true;
        host.tick_ms = 80;
        rec.on_key_event(0x42, up, &host, &settings);
        assert_eq!(
            codes(&rec),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp
            ]
        );
        let keys: Vec<_> = rec.commands().iter().filter_map(keyboard_info).collect();
        assert_eq!(keys, vec![(0x42, down), (0x42, up)]);
    }

    /// A non-modifier key held when the pause lands and released
    /// during the pause must not leave an unmatched down that
    /// chords every later command at playback: the first press of
    /// that key after resume synthesizes the missing release
    /// first, like a re-pressed mouse button. The event stream
    /// cannot tell that press from auto-repeat of a key held
    /// through the pause, so the held-through case is normalized
    /// the same way — release plus immediate re-press, with no
    /// intervening command and the recorded down count (the
    /// repeat count) preserved; only the first repeat after
    /// resume is normalized, later repeats record plainly.
    #[test]
    fn key_holder_released_during_pause_pairs_on_next_press() {
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };

        // Released during the pause, another key typed after
        // resume, then the holder pressed again: the missing
        // release is synthesized before the re-press instead of
        // recording Down,Down,Up around the intervening key.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 130;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (0x41, down),
                (0x42, down),
                (0x42, up),
                (0x41, up),
                (0x41, down),
                (0x41, up),
            ],
            "key holder down left unmatched across pause/resume"
        );

        // Held through the pause: the first auto-repeat after
        // resume normalizes to release + re-press, the next
        // repeat records plainly, and the down count is kept.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 170;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (0x41, down),
                (0x41, up),
                (0x41, down),
                (0x41, down),
                (0x41, up)
            ]
        );

        // Held through the pause and released before any
        // re-press: the release pairs normally, and a later
        // genuine press plus its auto-repeat record plainly —
        // no synthesized release anywhere.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 150;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 180;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (0x41, down),
                (0x41, up),
                (0x41, down),
                (0x41, down),
                (0x41, up)
            ]
        );

        // Re-press filtered out after resume: the synthesized
        // release still records, like a pairing release, so the
        // holder does not stay down; the filtered press's own
        // release then drops, and the next genuine tap is whole.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 110;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x41, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 130;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(0x41, down), (0x41, up), (0x41, down), (0x41, up)]
        );

        // Holder down trimmed away at the pause: nothing is
        // unmatched at resume, so the next press must not gain
        // a synthesized orphan release ahead of it.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        rec.trim_last_key_event(&settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(0x42, down), (0x42, up), (0x41, down), (0x41, up)]
        );

        // A bare modifier holder pairs the same way (split-chord
        // handling only owns modifiers whose partner was
        // filtered out; see the modifier-holder test below).
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_key_event(162, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![(162, down), (162, up), (162, down), (162, up)]
        );
    }

    /// A modifier held when the pause lands, with a partner
    /// already recorded, and released during the pause must not
    /// leave an unmatched down that chords every later command
    /// at playback: split-chord cleanup only covers modifiers
    /// whose partner was filtered out, so the first press after
    /// resume synthesizes the missing release, like a
    /// non-modifier holder. Held through the pause, the first
    /// auto-repeat normalizes the same way; a partner typed
    /// after resume still chords and the real release pairs
    /// plainly.
    #[test]
    fn modifier_holder_released_during_pause_pairs_on_next_press() {
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;
        let keys = |rec: &Recorder| -> Vec<(i32, KeyboardEventType)> {
            rec.commands().iter().filter_map(keyboard_info).collect()
        };

        // Partner recorded before the pause, modifier released
        // during it, another key typed after resume, then the
        // modifier pressed again.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 130;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (162, down),
                (0x41, down),
                (0x41, up),
                (0x42, down),
                (0x42, up),
                (162, up),
                (162, down),
                (162, up),
            ],
            "modifier holder down left unmatched across pause/resume"
        );

        // Held through the pause: first auto-repeat after resume
        // normalizes to release + re-press, later repeats plain.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 170;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (162, down),
                (0x41, down),
                (0x41, up),
                (162, up),
                (162, down),
                (162, down),
                (162, up),
            ]
        );

        // Held through the pause and used for a partner after
        // resume: no synthesized release, the real release pairs,
        // and a later genuine tap records plainly.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x42, up, &host, &settings);
        host.tick_ms = 130;
        rec.on_key_event(162, up, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 150;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (162, down),
                (0x41, down),
                (0x41, up),
                (0x42, down),
                (0x42, up),
                (162, up),
                (162, down),
                (162, up),
            ]
        );

        // macOS modifier path pairs the same way.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 40;
        rec.on_macos_modifier_event(162, false, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_macos_modifier_event(162, true, &host, &settings);
        host.tick_ms = 120;
        rec.on_macos_modifier_event(162, false, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (162, down),
                (0x41, down),
                (0x41, up),
                (162, up),
                (162, down),
                (162, up),
            ]
        );

        // Re-press filtered out after resume: the synthesized
        // release still records, like a pairing release.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 40;
        rec.on_key_event(162, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 110;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(162, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        host.tick_ms = 130;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 140;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (162, down),
                (0x41, down),
                (0x41, up),
                (162, up),
                (162, down),
                (162, up),
            ]
        );

        // Generic modifier (VK 17) holder pairs too.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(17, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 40;
        rec.on_key_event(17, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(17, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(17, up, &host, &settings);
        assert_eq!(
            keys(&rec),
            vec![
                (17, down),
                (0x41, down),
                (0x41, up),
                (17, up),
                (17, down),
                (17, up),
            ]
        );

        // Split chord (partner filtered out) still belongs to
        // split-chord cleanup: the down is dropped at resume and
        // the next genuine tap gains no synthesized orphan up.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        settings.enable_keyboard_recording = false;
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        settings.enable_keyboard_recording = true;
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(162, up, &host, &settings);
        assert_eq!(keys(&rec), vec![(162, down), (162, up)]);
    }

    /// A holder released during the pause and never re-pressed
    /// must not end the macro as an orphan down: `stop` appends
    /// the missing release for keys still marked pause-held.
    /// That spot is the only safe one — synthesizing at resume
    /// would break a chord held through the pause — and a key
    /// still held at stop plays back the same, since playback
    /// releases held input at finish anyway. Keys pressed after
    /// the resume keep the faithful-capture behaviour (see
    /// `stop_while_held_adds_no_synthetic_release`).
    #[test]
    fn pause_held_key_never_repressed_pairs_at_stop() {
        let down = KeyboardEventType::KeyDown;
        let up = KeyboardEventType::KeyUp;
        let out_keys = |cmds: &[SharedCommand]| -> Vec<(i32, KeyboardEventType)> {
            cmds.iter().filter_map(keyboard_info).collect()
        };

        // Released during the pause, never re-pressed.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_key_event(0x41, up, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x42, up, &host, &settings);
        let out = rec.stop();
        assert_eq!(
            out_keys(&out),
            vec![(0x41, down), (0x42, down), (0x42, up), (0x41, up)]
        );
        // A second stop must not duplicate the release.
        assert_eq!(out_keys(&rec.stop()), out_keys(&out));

        // Stopped while still paused, after the release was
        // gated out by the pause.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(out_keys(&rec.stop()), vec![(0x41, down), (0x41, up)]);

        // Modifier with a recorded partner, held through the
        // pause and still held at stop: paired at the end.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(162, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 30;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x42, down, &host, &settings);
        host.tick_ms = 120;
        rec.on_key_event(0x42, up, &host, &settings);
        assert_eq!(
            out_keys(&rec.stop()),
            vec![
                (162, down),
                (0x41, down),
                (0x41, up),
                (0x42, down),
                (0x42, up),
                (162, up),
            ]
        );

        // Released after resume: pairs normally, stop adds
        // nothing.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x41, up, &host, &settings);
        assert_eq!(out_keys(&rec.stop()), vec![(0x41, down), (0x41, up)]);

        // Pressed after the resume and held at stop: faithful
        // capture, no synthesized release.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0x41, down, &host, &settings);
        host.tick_ms = 20;
        rec.on_key_event(0x41, up, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_key_event(0x42, down, &host, &settings);
        assert_eq!(
            out_keys(&rec.stop()),
            vec![(0x41, down), (0x41, up), (0x42, down)]
        );
    }

    /// Mouse analogue of `pause_held_key_never_repressed_pairs_at_stop`:
    /// a button pressed before a pause, released during it (gate
    /// dropped the release) and never re-pressed must not end the
    /// macro as an orphan down that keeps dragging at playback —
    /// `stop` appends the missing release, on the side pinned at
    /// the recorded press, in place (`use_current_position_ignore_xy`)
    /// so it does not teleport the cursor. A button pressed (or
    /// re-pressed) after the resume and held at stop keeps the
    /// faithful-capture behaviour, like a key.
    #[test]
    fn pause_held_button_never_repressed_pairs_at_stop() {
        let out_codes = |cmds: &[SharedCommand]| -> Vec<MouseEventCodes> {
            cmds.iter().filter_map(mouse_code).collect()
        };

        // Released during the pause, never re-pressed; other
        // commands record after the resume.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_move(50, 50, &host, &settings);
        let out = rec.stop();
        assert_eq!(
            out_codes(&out),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::Move,
                MouseEventCodes::LeftButtonUp,
            ]
        );
        // The synthesized release fires in place, not at 0,0.
        let last_line = out.last().unwrap().lock().unwrap().to_line();
        assert_eq!(last_line, "Mouse : 0 : 0 : LeftButtonUp : 0 : 1 : 0");
        // A second stop must not duplicate the release.
        assert_eq!(out_codes(&rec.stop()), out_codes(&out));

        // Stopped while still paused, after the release was
        // gated out by the pause.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonUp, &host, &settings);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp
            ]
        );

        // Drag: down, move, released during the pause, more
        // moves after the resume — the release still pairs at
        // stop instead of leaving the whole tail dragging.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_move(30, 30, &host, &settings);
        rec.pause();
        host.tick_ms = 30;
        rec.on_mouse_button(30, 30, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_move(60, 60, &host, &settings);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::Move,
                MouseEventCodes::Move,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // Side pinned at the recorded press: invert on at the
        // press (stored as Right), toggled off during the pause —
        // the synthesized release is still the Right button.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        settings.invert_mouse_buttons = true;
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        settings.invert_mouse_buttons = false;
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::RightButtonDown,
                MouseEventCodes::RightButtonUp
            ]
        );

        // Mouse filter turned off after the resume: pairing at
        // stop is not gated by the filter, like a pairing
        // release.
        let (mut rec, mut host, mut settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::MiddleButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::MiddleButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        settings.enable_mouse_recording = false;
        host.tick_ms = 110;
        rec.on_mouse_move(50, 50, &host, &settings);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::MiddleButtonDown,
                MouseEventCodes::MiddleButtonUp
            ]
        );

        // Released after resume: pairs normally, stop adds
        // nothing.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp
            ]
        );

        // Re-pressed after resume and held at stop: the re-press
        // synthesizes the missing release first (existing
        // behaviour) and the new hold is faithful capture — no
        // second synthesized release at stop.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(50, 50, MouseEventCodes::LeftButtonDown, &host, &settings);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::LeftButtonDown,
            ]
        );

        // Pressed after the resume and held at stop: faithful
        // capture, no synthesized release.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        rec.pause();
        host.tick_ms = 100;
        rec.resume(&host);
        host.tick_ms = 110;
        rec.on_mouse_button(50, 50, MouseEventCodes::LeftButtonDown, &host, &settings);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::LeftButtonDown,
            ]
        );

        // Double-click holder: the stored 515 press injects no
        // button at playback (positioning only), so it is not a
        // holder — no release is synthesized for it at stop.
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_button(5, 5, MouseEventCodes::Other(515), &host, &settings);
        rec.pause();
        host.tick_ms = 40;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        assert_eq!(
            out_codes(&rec.stop()),
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::Other(515),
            ]
        );
    }

    /// Holders of both kinds released during a pause pair at
    /// `stop` in reverse press order, like a physical release:
    /// a modifier pressed before a drag button must still be
    /// down when the synthesized button release plays back, or
    /// the drop loses its modifier. Emitting every key release
    /// before every button release breaks that ordering.
    #[test]
    fn pause_held_key_and_button_pair_at_stop_in_reverse_press_order() {
        let (mut rec, mut host, settings) = started_recorder(9);
        host.tick_ms = 10;
        rec.on_key_event(162, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 11;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        rec.pause();
        host.tick_ms = 12;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);
        host.tick_ms = 13;
        rec.on_key_event(162, KeyboardEventType::KeyUp, &host, &settings);
        host.tick_ms = 100;
        rec.resume(&host);
        let out = rec.stop();
        let events: Vec<String> = out
            .iter()
            .map(|cmd| {
                if let Some((vk, event)) = keyboard_info(cmd) {
                    format!("key {vk} {event:?}")
                } else {
                    format!("mouse {:?}", mouse_code(cmd).unwrap())
                }
            })
            .collect();
        assert_eq!(
            events,
            vec![
                "key 162 KeyDown",
                "mouse LeftButtonDown",
                "mouse LeftButtonUp",
                "key 162 KeyUp",
            ]
        );
        // A second stop must not duplicate either release.
        assert_eq!(rec.stop().len(), out.len());
    }

    /// The pause/stop trimmer must treat generic Shift/Ctrl/Alt
    /// (VK 16/17/18) and Win/Command (VK 91/92) as modifiers,
    /// like chord handling does: a synthetic trigger chord fed
    /// to the hook verbatim (generic Ctrl + trigger key) would
    /// otherwise keep the generic modifier as an orphan down
    /// while only the trigger key is trimmed.
    #[test]
    fn trim_last_key_event_removes_generic_and_win_modifiers() {
        let mk = |vk: i32| {
            shared_cmd(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyDown,
            })
        };
        let vks = |cmds: &[SharedCommand]| -> Vec<i32> {
            cmds.iter()
                .filter_map(keyboard_info)
                .map(|(c, _)| c)
                .collect()
        };

        // Generic Ctrl + trigger key: both go, genuine key stays.
        let mut cmds = vec![mk(0x41), mk(17), mk(0x78)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![0x41]);

        // Win + trigger key.
        let mut cmds = vec![mk(0x41), mk(91), mk(0x78)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![0x41]);

        // Generic Alt plus sided Alt plus trigger key.
        let mut cmds = vec![mk(0x41), mk(18), mk(164), mk(0x78)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![0x41]);

        // Still only the FIRST non-modifier goes: an earlier
        // genuine key before the generic-modifier chord stays.
        let mut cmds = vec![mk(0x41), mk(0x42), mk(17), mk(0x78)];
        assert!(remove_last_key_event(&mut cmds, true));
        assert_eq!(vks(&cmds), vec![0x41, 0x42]);
    }

    /// Stopping while a button and a key are still held records
    /// exactly what was captured — no synthetic release is
    /// invented and none is duplicated by a second `stop()`.
    /// Playback is responsible for releasing held input at
    /// finish (pinned in the playback tests), so the recorded
    /// list stays a faithful capture.
    #[test]
    fn stop_while_held_adds_no_synthetic_release() {
        let (mut rec, mut host, settings) = started_recorder(0);
        host.tick_ms = 10;
        rec.on_key_event(0xA0, KeyboardEventType::KeyDown, &host, &settings);
        host.tick_ms = 20;
        rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
        host.tick_ms = 30;
        rec.on_mouse_move(50, 50, &host, &settings);
        let out = rec.stop();
        let out_lines: Vec<String> = out.iter().map(|c| c.lock().unwrap().to_line()).collect();
        assert_eq!(
            out_lines.last().map(String::as_str),
            Some("Mouse : 50 : 50 : Move : 0 : 0 : 0")
        );
        assert!(
            !out_lines
                .iter()
                .any(|l| l.contains("ButtonUp") || l.contains("KeyUp")),
            "{out_lines:?}"
        );
        assert_eq!(rec.stop().len(), out.len());
    }
}
