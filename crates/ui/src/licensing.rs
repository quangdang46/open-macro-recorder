//! Licensing surface — the `LicenseChecker`/`SerialGenerator` port's UI
//! side. The crypto, serial parsing, expiry math and trial-marker
//! filesystem live in `openrecorder_engine::license` (headless,
//! unit-tested); this module adapts them to app state and the
//! licensing-driven seams of the specification / the specification /
//! the specification / the specification / the specification.
//!
//! Persistence: C# stores `Email`/`Code` under
//! `HKCU\Software\OpenMacroRecorder`; this implementation keeps them in
//! `<config>/OpenMacroRecorder/license.json` (see
//! `engine::settings_store`) — same accepted JSON-store substitution
//! as every other HKCU value (internal design notes H9).
//!
//! Title nuance (`MainForm`): `_titleSuffix` is appended to `Text`
//! **once** during `Load` (`Text += _titleSuffix`); every later
//! `UpdateTitle()` writes `_titleBase` *without* the suffix, so the
//! suffix only survives on the initial title. This implementation reproduces this
//! via `title_license_suffix` (`edit_flow.rs`), which is set at load
//! and cleared on New/Open/SaveAs — matching the specified once-only
//! behaviour rather than rendering it permanently.
//!
//! TrialForm register feedback: `btnRegister_Click` reacts to the
//! `Register()` result — `OK` shows "Thank you for purchasing! Please
//! restart the application." and exits the app (inside `Register`
//! itself), `Wrong` shows "This serial number is invalid", `Expired`
//! shows the "Serial expired" upgrade Yes/No prompt (Yes -> upgrade
//! URL). The shell applies those steps in `apply_register_result`
//! (`dialog_shell.rs`).
//!
//! Updater: `is_new_version_available` stays `false` — the specified
//! plaintext-HTTP `getversion.ashx` channel is dead and was already
//! dropped (internal design notes A2). The license-driven branches
//! (`ExpiredLicense` UpdateFailForm, serial-expired trial caption) are
//! now reachable with a real stored serial.
//!
//! Everything here is data-level and headless-testable; the Slint
//! wrappers (`load_trial_form`, `apply_update_progress_status`,
//! `apply_update_fail_to_form`, ...) live in `dialogs_misc.rs` and are
//! reused, not duplicated.

use openrecorder_engine::license as eng;
use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store::{self, LicenseRecord};

use crate::dialogs_misc::{
    about_description_text, trial_view, LicenseVerify, TrialView, TRIAL_LENGTH_DAYS,
};

// ===========================================================================
// LicenseState — stored credentials + live verification
// ===========================================================================

/// `LicenseChecker` as app state: the stored `Email`/`Code` pair.
/// Verification runs on demand (the specified constructs a fresh
/// `LicenseChecker` — re-reading the registry — at every call site, so
/// on-demand verify is the faithful shape).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LicenseState {
    email: String,
    code: String,
}

impl LicenseState {
    /// Load the persisted record (`license.json`, or the one-time HKCU
    /// import on Windows).
    pub fn load() -> Self {
        let record = settings_store::load_license();
        Self {
            email: record.email,
            code: record.code,
        }
    }

    /// Explicit credentials — tests and the UpdateFailForm path.
    pub fn new(email: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            email: email.into(),
            code: code.into(),
        }
    }

    /// `licenseChecker.UserName` — the stored `Email` value.
    pub fn user_name(&self) -> &str {
        &self.email
    }

    /// `VerifySerialNumber() == VerifyResult.OK`.
    pub fn is_licensed(&self) -> bool {
        self.verify_serial() == LicenseVerify::Ok
    }

    /// `licenseChecker.UserName` when licensed (`Some` only on `OK`) —
    /// drives the `" (licensed to {user})"` title suffix and the About
    /// "Registered to:" line.
    pub fn registered_user(&self) -> Option<&str> {
        if self.is_licensed() {
            // Verification accepts a stored record with surrounding
            // whitespace (hand-edited file, imported value); the
            // display form must not carry it into the window title
            // or the About line (a trailing newline would forge an
            // extra line there).
            Some(self.email.trim())
        } else {
            None
        }
    }

    /// `_titleSuffix`: `" (licensed to {user})"` when licensed, else
    /// `" (UNLICENSED)"`.
    pub fn title_suffix(&self) -> String {
        title_suffix_for(self.registered_user())
    }

    /// `UpdateTitle` base (`_titleBase`) — the title *without* the
    /// license suffix. `file_path == None` + untouched -> `"Macro Recorder"`;
    /// `None` + touched -> `"OpenMacroRecorder - Untitled"`; a path ->
    /// `"OpenMacroRecorder - {path}"`.
    pub fn title_base(&self, file_path: Option<&str>, document_touched: bool) -> String {
        match file_path {
            // Display only, same rendering as the main window's
            // title path: one bounded escaped line, so a crafted
            // name cannot forge/reorder/hide inside the title or
            // make it unbounded. Ordinary paths render verbatim.
            Some(path) if !path.is_empty() => format!(
                "OpenMacroRecorder - {}",
                crate::dialog_text::bounded_title_path_line(path)
            ),
            _ if document_touched => "OpenMacroRecorder - Untitled".to_string(),
            _ => "Macro Recorder".to_string(),
        }
    }

    /// Title right after `Load` (`UpdateTitle()` + `Text += _titleSuffix`)
    /// and what `main_window.slint` renders permanently: base + suffix.
    pub fn window_title(&self, file_path: Option<&str>, document_touched: bool) -> String {
        format!(
            "{}{}",
            self.title_base(file_path, document_touched),
            self.title_suffix()
        )
    }

    /// `_miRegister.Visible = VerifySerialNumber() != VerifyResult.OK`.
    pub fn register_menu_visible(&self) -> bool {
        self.verify_serial() != LicenseVerify::Ok
    }

    /// `AboutForm` ctor `lblDescription` — `"Registered to: \n{user}"` or
    /// `"UNREGISTERED"` (delegates to the `dialogs_misc` port).
    pub fn about_description(&self) -> String {
        match self.registered_user() {
            Some(user) => about_description_text(Some(&display_registered_user(user))),
            None => about_description_text(None),
        }
    }

    /// `LicenseChecker.VerifySerialNumber()` mapped onto the UI enum:
    /// empty stored credentials -> `NotRegistered` (the stub's name for
    /// "nothing stored"), signature/format failure -> `Invalid`, expiry
    /// -> `Expired`, success -> `Ok`.
    pub fn verify_serial(&self) -> LicenseVerify {
        // Whitespace-only counts as empty, matching the engine's
        // empty-credential rule: a stored record of blanks is
        // "nothing stored", not a failed signature.
        if self.email.trim().is_empty() || self.code.trim().is_empty() {
            return LicenseVerify::NotRegistered;
        }
        match eng::verify_credentials(&self.email, &self.code) {
            eng::VerifyResult::Ok => LicenseVerify::Ok,
            eng::VerifyResult::Expired => LicenseVerify::Expired,
            eng::VerifyResult::Wrong => LicenseVerify::Invalid,
        }
    }

    /// `LicenseChecker.Register(user, serial)`: trims the inputs,
    /// verifies, and on `OK` persists `Email`/`Code` (the specified then shows
    /// the thank-you MessageBox and exits — the caller performs those
    /// UI steps from the returned verdict).
    ///
    /// Returns `Err` when the credential write fails — the specified
    /// `regKey.SetValue`/`File.WriteAllText` throw propagates out of the
    /// click handler as an unhandled exception, so the caller surfaces
    /// it instead of reporting `Ok` for a registration that was never
    /// persisted.
    pub fn register(&self, username: &str, serial: &str) -> std::io::Result<LicenseVerify> {
        let username = username.trim();
        let serial = serial.trim();
        // A pasted field orders of magnitude past any real username
        // or serial (a serial is well under a hundred characters)
        // is rejected up front instead of feeding megabytes through
        // verification on the UI thread on every retry click.
        if username.chars().count() > MAX_REGISTER_FIELD_CHARS
            || serial.chars().count() > MAX_REGISTER_FIELD_CHARS
        {
            return Ok(LicenseVerify::Invalid);
        }
        // Empty credentials are rejected before the serial pattern
        // can match on its own. A username of nothing but paste
        // artefacts (zero-width / BOM / control characters) is
        // empty in every sense that matters, even though `trim`
        // leaves it non-empty.
        let cleaned = cleaned_register_username(username);
        if cleaned.is_empty() || serial.is_empty() {
            return Ok(LicenseVerify::Invalid);
        }
        let persist = |name: &str| -> std::io::Result<LicenseVerify> {
            let record = LicenseRecord {
                email: name.to_string(),
                code: serial.to_string(),
            };
            settings_store::save_license(&record)?;
            Ok(LicenseVerify::Ok)
        };
        match eng::verify_credentials(username, serial) {
            eng::VerifyResult::Ok => persist(username),
            eng::VerifyResult::Expired => Ok(LicenseVerify::Expired),
            eng::VerifyResult::Wrong if cleaned != username => {
                // The serial side already drops paste artefacts
                // (whitespace, control and format characters from a
                // PDF / web page / rich-text email); the username
                // side did not, so a line-wrapped or zero-width-
                // carrying paste failed as "invalid serial" with no
                // hint. Retry with the artefacts removed and persist
                // the form that actually verifies — a strict
                // superset: the exact form above wins whenever it
                // verifies, so a username that legitimately contains
                // spaces is unaffected.
                match eng::verify_credentials(&cleaned, serial) {
                    eng::VerifyResult::Ok => persist(&cleaned),
                    eng::VerifyResult::Expired => Ok(LicenseVerify::Expired),
                    eng::VerifyResult::Wrong => Ok(LicenseVerify::Invalid),
                }
            }
            eng::VerifyResult::Wrong => Ok(LicenseVerify::Invalid),
        }
    }

    /// `GetTrialDaysLeft(40)` — real marker-file countdown.
    pub fn trial_days_left(&self) -> i32 {
        eng::trial_days_left(TRIAL_LENGTH_DAYS)
    }

    /// Whether a launch may create/touch the trial marker (starting
    /// the 40-day clock on first run). Mirrors [`Self::trial_view`]:
    /// the `TrialForm` ctor only calls `GetTrialDaysLeft(40)` in the
    /// non-`Expired` branches, and a licensed launch skips the gate
    /// entirely — so neither an `Ok` nor an `Expired` stored serial
    /// starts the clock. `NotRegistered`/`Invalid` launches show the
    /// live trial view, whose ctor call is what starts it.
    pub fn starts_trial_clock_on_launch(&self) -> bool {
        matches!(
            self.verify_serial(),
            LicenseVerify::NotRegistered | LicenseVerify::Invalid
        )
    }

    /// `GetSerialExpirationDate() < DateTime.Now` — only meaningful for
    /// a licensed (`OK`) serial; non-release-limited serials get
    /// `now + 1 month` so this is never true for them.
    pub fn serial_expired(&self) -> bool {
        if self.verify_serial() != LicenseVerify::Ok {
            return false;
        }
        match eng::serial_expiration_date(&self.email, &self.code) {
            // `DateTime.MinValue < DateTime.Now` is true; unreachable
            // for an OK serial but mirrored anyway.
            Some(exp) => exp < chrono::Local::now().naive_local(),
            None => true,
        }
    }

    /// Plain `new TrialForm()` ctor view — real trial days + expired
    /// states (`trial_view` ports the ctor branch logic).
    ///
    /// `TrialForm` ctor calls `GetTrialDaysLeft(40)` only in the
    /// non-`Expired` branches: a stored serial
    /// that verifies `Expired` never touches the trial marker, so an
    /// expired serial must not create `.trial/config.ini` on first
    /// run. `days_left` is unused on that branch, so a placeholder 0
    /// is passed without calling [`Self::trial_days_left`].
    pub fn trial_view(&self) -> TrialView {
        // Only a launch that can actually use the trial may start
        // its clock (see `starts_trial_clock_on_launch`): an
        // `Expired` serial gets the serial-expired caption, and a
        // licensed (`Ok`) record reaching this view — the Register
        // dialog stays reachable when the startup menu snapshot is
        // stale — must not create the marker and burn trial days
        // the user is not using. The day count is unused on the
        // expired branch and only feeds the caption on the licensed
        // one, so placeholders are passed without touching the
        // marker.
        match self.verify_serial() {
            LicenseVerify::Expired => trial_view(0, true),
            LicenseVerify::Ok => trial_view(TRIAL_LENGTH_DAYS, false),
            LicenseVerify::NotRegistered | LicenseVerify::Invalid => {
                trial_view(self.trial_days_left(), false)
            }
        }
    }

    /// Help > Register... path: `new TrialForm()` + `DisableEvaluateBtn()`
    /// — same ctor captions, Evaluate force-disabled.
    pub fn register_view(&self) -> TrialView {
        TrialView {
            evaluate_enabled: false,
            ..self.trial_view()
        }
    }
}

/// `_titleSuffix` computation shared by [`LicenseState::title_suffix`] and
/// tests: `Some(user)` -> `" (licensed to {user})"`, `None` ->
/// `" (UNLICENSED)"`.
pub fn title_suffix_for(registered_user: Option<&str>) -> String {
    match registered_user {
        Some(user) => format!(" (licensed to {})", display_registered_user(user)),
        None => " (UNLICENSED)".to_string(),
    }
}

/// Upper bound for one Register field — the engine's credential
/// cap, shared so the form and stored-record verification reject
/// exactly the same fields. Real serials are well under a hundred
/// characters and usernames are names or email addresses, so this
/// only ever rejects paste accidents.
const MAX_REGISTER_FIELD_CHARS: usize = eng::MAX_CREDENTIAL_CHARS;

/// Username with paste artefacts removed: whitespace (including
/// non-breaking and other Unicode spaces a line wrap introduces),
/// control characters, and invisible or blank-placeholder
/// characters outside their script context (the shared set in
/// [`openrecorder_engine::display_text`]: zero-width/bidi format
/// chars, the soft hyphen, tag chars outside a flag sequence,
/// Hangul fillers, the braille blank, stray variation selectors
/// and the remaining default-ignorables). Script-context
/// spelling stays — a flag tag sequence, braille word spacing,
/// a Hangul filler beside a Hangul letter, a variation selector
/// after a base, and a ZWNJ/ZWJ in joining context — so cleaning
/// never decomposes a name that is spelled with them. Used only
/// as a retry form in [`LicenseState::register`] after the exact
/// form fails (and to tell an artefacts-only field from a real
/// one); the exact form is tried first and persisted verbatim
/// when it verifies.
fn cleaned_register_username(username: &str) -> String {
    let chars: Vec<char> = username.chars().collect();
    let keep_tag = openrecorder_engine::display_text::flag_tag_keep_mask(&chars);
    chars
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            !c.is_whitespace()
                && !c.is_control()
                && (keep_tag[*i]
                    || !openrecorder_engine::display_text::escapes_in_context(
                        **c,
                        i.checked_sub(1).map(|j| chars[j]),
                        chars.get(i + 1).copied(),
                        true,
                    ))
        })
        .map(|(_, c)| *c)
        .collect()
}

/// Registered-user name as it may appear in the window title and the
/// About line: one line (whitespace/control runs collapse to a single
/// space, so a stored newline cannot forge an extra line), with
/// invisible or blank-placeholder characters outside their script
/// context escaped (the shared set in
/// [`openrecorder_engine::display_text`]: bidi/zero-width format
/// chars, the soft hyphen, a BOM, tag chars outside a flag
/// sequence, Hangul fillers, the braille blank and stray
/// variation selectors), like the macro path in the same title,
/// so a stored name differing from a plain one only by an
/// isolated zero-width char cannot impersonate it and a name of
/// nothing but such chars stays visibly a name; and
/// length-bounded (the cap counts the escaped form) so an
/// extreme stored name cannot blow up the title or the
/// fixed-size About dialog. Script-context spelling renders as
/// written: a subdivision-flag tag sequence, braille word
/// spacing, a Hangul filler beside a Hangul letter, a variation
/// selector after a base, and a ZWNJ/ZWJ in joining context.
/// Shared by both display paths so they cannot drift apart, and
/// idempotent, so the About path may re-apply it. Display only:
/// the stored name itself is untouched.
pub(crate) fn display_registered_user(user: &str) -> String {
    const MAX_DISPLAY_CHARS: usize = 256;
    let chars: Vec<char> = user.chars().collect();
    let keep_tag = openrecorder_engine::display_text::flag_tag_keep_mask(&chars);
    let mut out = String::new();
    let mut pending_space = false;
    for (i, &c) in chars.iter().enumerate() {
        if c.is_whitespace() || c.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        if !keep_tag[i]
            && openrecorder_engine::display_text::escapes_in_context(
                c,
                i.checked_sub(1).map(|j| chars[j]),
                chars.get(i + 1).copied(),
                true,
            )
        {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
            continue;
        }
        out.push(c);
    }
    // The shared cut rule: grapheme-boundary head, no rendered
    // escape split, at most the cap.
    openrecorder_engine::display_text::bounded_rendered_prefix(&out, MAX_DISPLAY_CHARS)
}

// ===========================================================================
// Register() result -> UI steps
// ===========================================================================

/// `LicenseChecker.Register` MessageBox texts (verbatim).
pub const REGISTER_THANKS_MESSAGE: &str =
    "Thank you for purchasing! Please restart the application.";
pub const REGISTER_INVALID_MESSAGE: &str = "This serial number is invalid";
/// `TrialForm.btnRegister_Click` upgrade prompt — only reachable when
/// `Register()` returns `Expired`.
pub const TRIAL_SERIAL_EXPIRED_MESSAGE: &str = "Gosh, sorry, your serial number is not valid for this version. Would you like to purchase an upgrade? It's only half the price for you.";
pub const TRIAL_SERIAL_EXPIRED_TITLE: &str = "Serial expired";

// ===========================================================================
// Help > Check for updates... -> Updater stub
// ===========================================================================

/// `Updater.IsNewVersionAvailable` under the stub: **no network calls are
/// made at all** (internal design notes A2), so this is always `false` — the same
/// outcome as the specified `catch { return false; }` WebClient failure path.
pub fn is_new_version_available() -> bool {
    false
}

/// `Updater.UpdateApplication` early-out: skipped entirely when
/// `Settings.CheckForUpdates == false` AND the last check was < 5 days ago
/// (`(DateTime.Now - _lastUpdateCheck).Days < 5`). Note the specified condition —
/// a manual "Check for updates..." sets `CheckForUpdates = true` first, so
/// it always proceeds.
pub fn update_check_skipped(check_for_updates: bool, days_since_last_check: i64) -> bool {
    !check_for_updates && days_since_last_check < 5
}

/// The UI step `Updater.UpdateApplication`/`PromptAndInstallUpdates`
/// reduces to. Order matters: `NewVersionPrompt` precedes any
/// `UpdateProgress`; `ExpiredLicense` replaces the prompt entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheck {
    /// No UI at all: probe returned false and `ShowLatestVerMsg == false`,
    /// or the early-out gate skipped the check.
    Silent,
    /// Manual check with no updater backend: open the releases page
    /// so the user can compare versions themselves. Deliberate
    /// divergence from the specified `MessageBox.Show("You are using
    /// the latest version!")` tail — the probe here never reaches a
    /// server (`is_new_version_available` is stubbed false), so that
    /// box claimed a result no check had produced, every time.
    OpenReleasesPage,
    /// `UpdateFailForm` ("Updates expired") — only when a *licensed*
    /// serial's free-upgrades window expired
    /// (`VerifySerialNumber() == OK && GetSerialExpirationDate() < now`).
    /// Reachable now that real serials verify.
    ExpiredLicense,
    /// `PromptAndInstallUpdates` MessageBox (Yes/No/Cancel) —
    /// "New version of Macro Recorder is available...".
    NewVersionPrompt,
}

/// Verbatim `PromptAndInstallUpdates` MessageBox text/title.
pub const UPDATE_PROMPT_MESSAGE: &str =
    "New version of Macro Recorder is available. Would you like to download it?\n\nClick 'cancel' to disable updates forever.";
pub const UPDATE_PROMPT_TITLE: &str = "Macro Recorder: New version";

/// `Updater.UpdateApplication` reduced to its next UI step.
/// `show_latest_ver_msg` is `Updater.ShowLatestVerMsg` (`CheckUpdates()`
/// sets it `true`). `new_version_available` is the
/// [`is_new_version_available`] probe result — injectable for tests.
pub fn check_for_updates_with(
    license: &LicenseState,
    new_version_available: bool,
    show_latest_ver_msg: bool,
) -> UpdateCheck {
    if !new_version_available {
        return if show_latest_ver_msg {
            UpdateCheck::OpenReleasesPage
        } else {
            UpdateCheck::Silent
        };
    }
    // `licenseChecker.VerifySerialNumber() == OK && GetSerialExpirationDate()
    //  < DateTime.Now` -> UpdateFailForm; otherwise the download prompt.
    if license.verify_serial() == LicenseVerify::Ok && license.serial_expired() {
        UpdateCheck::ExpiredLicense
    } else {
        UpdateCheck::NewVersionPrompt
    }
}

/// [`check_for_updates_with`] with the stub probe ([`is_new_version_available`]
/// -> always `false`, so this always yields `OpenReleasesPage`/`Silent`).
pub fn check_for_updates(license: &LicenseState, show_latest_ver_msg: bool) -> UpdateCheck {
    check_for_updates_with(license, is_new_version_available(), show_latest_ver_msg)
}

/// `PromptAndInstallUpdates` MessageBox result (`MessageBoxButtons.YesNoCancel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePromptChoice {
    Yes,
    No,
    Cancel,
}

/// `PromptAndInstallUpdates` tail: `Yes` -> show `UpdateProgress`,
/// download `MacroRecorderSetup.exe` and launch it, then
/// `Environment.Exit(0)`; `Cancel` -> `Settings.CheckForUpdates = false`;
/// `No` -> nothing. Returns `true` when the shell should show
/// `UpdateProgressForm`.
///
/// Stub note: the download/launch/exit is **not** performed — there is no
/// network and no installer (internal design notes A2). The shell shows the
/// progress dialog for compatibility ([`crate::dialogs_misc::apply_update_progress_status`]
/// with `UPDATE_PROGRESS_DEFAULT_STATUS`) and closes it; it must NOT exit
/// the app.
pub fn apply_update_prompt(choice: UpdatePromptChoice, settings: &mut Settings) -> bool {
    match choice {
        UpdatePromptChoice::Yes => true,
        UpdatePromptChoice::No => false,
        UpdatePromptChoice::Cancel => {
            settings.check_for_updates = false;
            false
        }
    }
}

/// `UpdateFailForm.btnOK_Click` — `rbEnterSerial` calls
/// `LicenseChecker.Register(user, serial)` and **discards the return
/// value**, but `Register`'s own side effects still run: `OK` persists +
/// thank-you box + `Application.Exit`, `Wrong` shows the invalid box.
/// The shell applies the same result handling for those.
pub fn update_fail_serial_attempt(
    username: &str,
    serial: &str,
) -> std::io::Result<LicenseVerify> {
    // `Register` only uses its arguments; stored creds are irrelevant.
    LicenseState::default().register(username, serial)
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------- LicenseState / title -------------------------------

    #[test]
    fn empty_state_is_unregistered() {
        let lic = LicenseState::new("", "");
        assert!(!lic.is_licensed());
        assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
        assert_eq!(lic.registered_user(), None);
        assert!(!lic.serial_expired());
        assert!(lic.register_menu_visible());
        assert_eq!(lic.about_description(), "UNREGISTERED");
    }

    #[test]
    fn garbage_stored_serial_is_invalid_not_ok() {
        let lic = LicenseState::new("jane", "not-a-serial");
        assert_eq!(lic.verify_serial(), LicenseVerify::Invalid);
        assert!(!lic.is_licensed());
        assert!(lic.register_menu_visible());
    }

    #[test]
    fn bypass_serial_stored_is_expired() {
        // XXXX-XXXX-XXXX-XXXX -> Expired (build date > 2014-01-31), which
        // the TrialForm renders as the serial-expired caption.
        let lic = LicenseState::new("jane", "AAAA-BBBB-CCCC-DDDD");
        assert_eq!(lic.verify_serial(), LicenseVerify::Expired);
        assert!(!lic.is_licensed());
        // (trial_view's serial-expired branch is covered by
        // dialogs_misc::trial_view tests — calling it here would create
        // the real trial marker.)
    }

    #[test]
    fn expired_serial_does_not_start_trial_clock_on_launch() {
        // The startup pre-call in `run_ui` must not create the trial
        // marker for a stored serial that verifies Expired: the gate
        // shows the serial-expired caption with Evaluate disabled, so
        // the user cannot use the trial whose clock would be running
        // (same branch rule `trial_view` already applies).
        let expired = LicenseState::new("jane", "AAAA-BBBB-CCCC-DDDD");
        assert_eq!(expired.verify_serial(), LicenseVerify::Expired);
        assert!(!expired.starts_trial_clock_on_launch());
        // No stored serial / a garbage one still starts the clock —
        // those launches get the live trial view with Evaluate.
        assert!(LicenseState::new("", "").starts_trial_clock_on_launch());
        assert!(LicenseState::new("jane", "not-a-serial").starts_trial_clock_on_launch());
    }

    #[test]
    fn register_rejects_bad_serials_without_persisting() {
        let lic = LicenseState::new("", "");
        // Wrong -> Invalid (the "This serial number is invalid" path).
        assert_eq!(
            lic.register("jane", "bogus").unwrap(),
            LicenseVerify::Invalid
        );
        // Bypass serial -> Expired, NOT persisted either.
        assert_eq!(
            lic.register("jane", "AAAA-BBBB-CCCC-DDDD").unwrap(),
            LicenseVerify::Expired
        );
        // Empty (post-trim) username -> Invalid: C# VerifySerialNumber
        // rejects empty credentials before the bypass regex can match
        // the serial alone.
        assert_eq!(
            lic.register("  ", "AAAA-BBBB-CCCC-DDDD").unwrap(),
            LicenseVerify::Invalid
        );
        // Nothing was written — the in-memory state stays empty.
        assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
    }

    #[test]
    fn register_whitespace_only_serial_is_invalid_not_expired() {
        let lic = LicenseState::new("", "");
        // Empty / whitespace-only serial (post-trim) is rejected as
        // invalid — never the Expired upgrade prompt, and nothing
        // persists on either path.
        assert_eq!(lic.register("jane", "").unwrap(), LicenseVerify::Invalid);
        assert_eq!(
            lic.register("jane", "  \t\r\n ").unwrap(),
            LicenseVerify::Invalid
        );
        // Padding around a real (bypass) serial is trimmed before
        // verification, so a pasted serial with surrounding
        // whitespace reaches the same verdict as the clean one.
        assert_eq!(
            lic.register("  jane  ", "  AAAA-BBBB-CCCC-DDDD \n")
                .unwrap(),
            LicenseVerify::Expired
        );
        assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
    }

    #[test]
    fn whitespace_only_stored_credentials_are_not_registered() {
        // Blanks in the stored record are "nothing stored", not a
        // failed signature — same empty rule the engine applies.
        for (email, code) in [("  ", "AAAA-BBBB-CCCC-DDDD"), ("jane", " \t\n"), (" ", " ")] {
            let lic = LicenseState::new(email, code);
            assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
            assert!(!lic.is_licensed());
            assert!(lic.starts_trial_clock_on_launch());
        }
    }

    #[test]
    fn register_format_only_username_is_invalid_not_expired() {
        let lic = LicenseState::new("", "");
        // Zero-width / BOM / bidi-only usernames survive `trim`, so
        // they used to reach verification and surface the Expired
        // upgrade prompt for an effectively empty field.
        for name in [
            "\u{200b}",
            " \u{feff}\u{200d} ",
            "\u{202e}",
            // Blank placeholders / tag chars only: empty in every
            // sense that matters, like the zero-width-only names.
            "\u{e0067}\u{3164}\u{2800}\u{fe0f}",
            "\u{2065}\u{00ad}",
        ] {
            assert_eq!(
                lic.register(name, "AAAA-BBBB-CCCC-DDDD").unwrap(),
                LicenseVerify::Invalid,
                "username {name:?}"
            );
        }
        assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
    }

    #[test]
    fn register_extreme_paste_is_rejected_without_verifying() {
        let lic = LicenseState::new("", "");
        // Past the cap the verdict is Invalid even when the paste
        // contains a serial-shaped substring that would otherwise
        // classify Expired — no megabyte verification on retry.
        let huge_name = "a".repeat(MAX_REGISTER_FIELD_CHARS + 1);
        assert_eq!(
            lic.register(&huge_name, "AAAA-BBBB-CCCC-DDDD").unwrap(),
            LicenseVerify::Invalid
        );
        let huge_serial = format!(
            "{}AAAA-BBBB-CCCC-DDDD",
            "x".repeat(MAX_REGISTER_FIELD_CHARS)
        );
        assert_eq!(
            lic.register("jane", &huge_serial).unwrap(),
            LicenseVerify::Invalid
        );
        // At the cap the field still verifies normally.
        let at_cap_name = "a".repeat(MAX_REGISTER_FIELD_CHARS);
        assert_eq!(
            lic.register(&at_cap_name, "AAAA-BBBB-CCCC-DDDD").unwrap(),
            LicenseVerify::Expired
        );
        assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
    }

    #[test]
    fn cleaned_username_drops_paste_artefacts_only() {
        // Line-wrap space, NBSP, tab/newline, zero-width, BOM and
        // bidi controls go; real name characters (including
        // non-ASCII letters) stay.
        assert_eq!(
            cleaned_register_username(" jane@exa mple.com\u{200b} "),
            "jane@example.com"
        );
        assert_eq!(cleaned_register_username("Jane\u{00a0}Smith"), "JaneSmith");
        assert_eq!(
            cleaned_register_username("Nguy\u{1ec5}n\tV\u{0103}n"),
            "Nguy\u{1ec5}nV\u{0103}n"
        );
        assert_eq!(cleaned_register_username("\u{feff}\u{202e}"), "");
        // The shared set beyond the older zero-width/bidi subset
        // goes too — tag chars, blank placeholders outside their
        // script, stray variation selectors, the soft hyphen and
        // the remaining default-ignorables — and an isolated
        // joiner goes; script-context spelling (flag sequence,
        // braille spacing, Hangul filler, selector after a base,
        // joining ZWNJ) stays, so cleaning never decomposes a
        // name spelled with them.
        assert_eq!(
            cleaned_register_username(
                "jane\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}smith \u{200d} x"
            ),
            "janesmithx"
        );
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(cleaned_register_username(england), england);
        assert_eq!(
            cleaned_register_username("\u{2801}\u{2800}\u{2803}"),
            "\u{2801}\u{2800}\u{2803}"
        );
        assert_eq!(
            cleaned_register_username("\u{3131}\u{3164}\u{2764}\u{fe0f}"),
            "\u{3131}\u{3164}\u{2764}\u{fe0f}"
        );
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}";
        assert_eq!(cleaned_register_username(persian), persian);
        // A bogus serial stays Invalid on both the exact and the
        // cleaned retry form, and nothing persists.
        let lic = LicenseState::new("", "");
        assert_eq!(
            lic.register("jane @example.com", "bogus").unwrap(),
            LicenseVerify::Invalid
        );
        assert_eq!(lic.verify_serial(), LicenseVerify::NotRegistered);
    }

    #[test]
    fn display_name_is_single_line_and_bounded() {
        // A stored newline/control run cannot forge an extra line
        // in the title or About text; bidi/zero-width chars escape,
        // so a name differing only by one cannot impersonate the
        // plain name in the title suffix.
        assert_eq!(
            title_suffix_for(Some("  Jane\nSmith\r\t ")),
            " (licensed to Jane Smith)"
        );
        assert_eq!(
            display_registered_user("Jane\u{202e} \u{200b}Smith"),
            "Jane\\u{202e} \\u{200b}Smith"
        );
        let long = "a".repeat(300);
        let shown = display_registered_user(&long);
        assert_eq!(shown.chars().count(), 256);
        assert!(shown.ends_with('\u{2026}'));
        // An escape-heavy name backs off a whole escape instead
        // of splitting one at the cap, and a combining sequence
        // is never left half-shown.
        assert_eq!(
            display_registered_user(&"\u{200b}".repeat(100)),
            format!("{}\u{2026}", "\\u{200b}".repeat(31))
        );
        let combining = display_registered_user(&"e\u{301}".repeat(200));
        assert!(combining.chars().count() <= 256, "{combining}");
        assert!(combining.ends_with("e\u{301}\u{2026}"), "{combining}");
        // Every escaped format range, at both ends; a name made
        // only of format characters stays visibly a name, and
        // exactly-at-bound names are not truncated.
        assert_eq!(
            display_registered_user("Jane\u{200f}\u{202a}\u{2066} \u{2069}\u{feff}Smith"),
            "Jane\\u{200f}\\u{202a}\\u{2066} \\u{2069}\\u{feff}Smith"
        );
        assert_eq!(
            display_registered_user(" \t\u{200b}\u{202e} "),
            "\\u{200b}\\u{202e}"
        );
        assert_ne!(
            display_registered_user("Jane\u{200b}Smith"),
            display_registered_user("JaneSmith")
        );
        // Tag chars, blank placeholders outside their script,
        // stray variation selectors, the soft hyphen and the
        // remaining default-ignorables escape like the message
        // title set, so a stored name carrying them cannot look
        // empty-but-licensed or impersonate the plain name in
        // the title/About line; a name of nothing but blank
        // placeholders stays visibly non-empty.
        assert_eq!(
            display_registered_user("Jane\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}Smith"),
            "Jane\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{ad}Smith"
        );
        assert_eq!(
            display_registered_user("\u{3164}\u{2800}\u{e0067}"),
            "\\u{3164}\\u{2800}\\u{e0067}"
        );
        // Script-context spelling renders as written: a flag tag
        // sequence, braille word spacing, a Hangul filler beside
        // a Hangul letter, a variation selector after a base, and
        // a joining ZWNJ; an isolated joiner still escapes.
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(display_registered_user(england), england);
        assert_eq!(
            display_registered_user("\u{2801}\u{2800}\u{2803}"),
            "\u{2801}\u{2800}\u{2803}"
        );
        assert_eq!(
            display_registered_user("\u{3131}\u{3164} \u{2764}\u{fe0f}"),
            "\u{3131}\u{3164} \u{2764}\u{fe0f}"
        );
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}";
        assert_eq!(display_registered_user(persian), persian);
        assert_eq!(
            display_registered_user("Jane \u{200d} Smith"),
            "Jane \\u{200d} Smith"
        );
        assert_eq!(
            display_registered_user(&"b".repeat(256)).chars().count(),
            256
        );
        assert!(!display_registered_user(&"b".repeat(256)).ends_with('\u{2026}'));
    }

    #[test]
    fn expired_serial_trial_view_needs_no_marker() {
        // The serial-expired branch must not touch the trial marker
        // (safe to call here): caption shown, Evaluate disabled.
        let lic = LicenseState::new("jane", "AAAA-BBBB-CCCC-DDDD");
        let view = lic.trial_view();
        assert!(view.show_serial_expired);
        assert!(!view.evaluate_enabled);
        let register = lic.register_view();
        assert!(register.show_serial_expired);
        assert!(!register.evaluate_enabled);
    }

    #[test]
    fn title_suffix_and_window_title() {
        let lic = LicenseState::new("", "");
        assert_eq!(lic.title_suffix(), " (UNLICENSED)");
        assert_eq!(title_suffix_for(None), " (UNLICENSED)");
        assert_eq!(title_suffix_for(Some("Jane")), " (licensed to Jane)");
        // Bead format: "OpenMacroRecorder - {file} (UNLICENSED)".
        assert_eq!(
            lic.window_title(Some("/tmp/m.mcr"), true),
            "OpenMacroRecorder - /tmp/m.mcr (UNLICENSED)"
        );
        assert_eq!(
            lic.window_title(None, true),
            "OpenMacroRecorder - Untitled (UNLICENSED)"
        );
        // C# untouched + untitled base is bare "Macro Recorder"; the suffix
        // is appended once at Load.
        assert_eq!(lic.window_title(None, false), "Macro Recorder (UNLICENSED)");
        // title_base drops the suffix (later UpdateTitle calls in C#).
        assert_eq!(
            lic.title_base(Some("/tmp/m.mcr"), true),
            "OpenMacroRecorder - /tmp/m.mcr"
        );
        assert_eq!(
            lic.title_base(None, true),
            "OpenMacroRecorder - Untitled"
        );
        assert_eq!(lic.title_base(None, false), "Macro Recorder");
    }

    #[test]
    fn window_title_path_is_one_bounded_escaped_line() {
        // The composed title must render the path like the main
        // window does (one bounded escaped line), never verbatim:
        // a crafted name cannot forge a second title line, reorder
        // or hide inside its own, or hand the titlebar an
        // unbounded string. An ordinary path is unchanged.
        let lic = LicenseState::new("", "");
        let evil = "/tmp/evil\nOpenMacroRecorder - fake\r\t\u{1b}[31m\u{202e}\
                    a\u{200b}b \u{200c} c \u{200d} d\u{2060}e\u{00ad}f\u{feff}g.mcr";
        let title = lic.window_title(Some(evil), true);
        assert_eq!(title.lines().count(), 1, "{title:?}");
        assert!(
            title.contains(
                "evil\\nOpenMacroRecorder - fake\\r\\t\\u{1b}[31m\\u{202e}\
                 a\\u{200b}b \\u{200c} c \\u{200d} d\\u{2060}e\\u{ad}f\\u{feff}g.mcr (UNLICENSED)"
            ),
            "{title:?}"
        );
        assert!(
            !title.contains([
                '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{00ad}', '\u{feff}', '\u{202e}'
            ]),
            "{title:?}"
        );
        // A name of nothing but zero-width chars still
        // shows as a name, not as an empty (Untitled) title.
        assert_eq!(
            lic.title_base(Some("\u{200b}\u{2060}"), true),
            "OpenMacroRecorder - \\u{200b}\\u{2060}"
        );
        // Extreme length elides within the shared line bound,
        // keeping the file-name tail.
        let long = format!("/{}/tail.mcr", "a".repeat(5000));
        let title = lic.title_base(Some(&long), true);
        assert!(title.chars().count() <= 384 + 20, "{}", title.len());
        assert!(title.ends_with("tail.mcr"), "{title:?}");
    }

    // ---------------- TrialForm -------------------------------------------

    // NOTE: `trial_view()`/`register_view()` are not unit-tested here —
    // they call `trial_days_left()`, which creates the real trial marker
    // under the user config dir (a test run must not start the dev's
    // trial clock). The caption branches are covered by
    // `dialogs_misc::trial_view` tests and the day math by
    // `engine::license` tests.

    #[test]
    fn register_message_consts_are_verbatim() {
        assert_eq!(
            REGISTER_THANKS_MESSAGE,
            "Thank you for purchasing! Please restart the application."
        );
        assert_eq!(REGISTER_INVALID_MESSAGE, "This serial number is invalid");
        assert!(TRIAL_SERIAL_EXPIRED_MESSAGE.contains("not valid for this version"));
        assert!(TRIAL_SERIAL_EXPIRED_MESSAGE.contains("half the price"));
        assert_eq!(TRIAL_SERIAL_EXPIRED_TITLE, "Serial expired");
    }

    // ---------------- Updater ----------------------------------------------

    #[test]
    fn probe_is_always_unavailable() {
        // No network calls at all (internal design notes A2).
        assert!(!is_new_version_available());
    }

    #[test]
    fn update_gate_matches_csharp_condition() {
        // `!CheckForUpdates && days < 5` -> skip.
        assert!(update_check_skipped(false, 0));
        assert!(update_check_skipped(false, 4));
        assert!(!update_check_skipped(false, 5));
        assert!(!update_check_skipped(false, 30));
        // CheckForUpdates == true always proceeds (menu sets it first).
        assert!(!update_check_skipped(true, 0));
    }

    #[test]
    fn check_for_updates_stub_opens_releases_page() {
        let lic = LicenseState::new("", "");
        // Manual check: no backend probe ran, so the honest outcome is
        // the releases page — never a "latest version" claim.
        assert_eq!(check_for_updates(&lic, true), UpdateCheck::OpenReleasesPage);
        // Silent when the flag is off.
        assert_eq!(check_for_updates(&lic, false), UpdateCheck::Silent);
    }

    #[test]
    fn check_for_updates_flow_states() {
        let lic = LicenseState::new("", "");
        // New version + unlicensed -> download prompt (the UpdateFailForm
        // branch needs VerifySerialNumber() == OK && expired serial).
        assert_eq!(
            check_for_updates_with(&lic, true, true),
            UpdateCheck::NewVersionPrompt
        );
        // No new version -> releases page regardless of license state.
        assert_eq!(
            check_for_updates_with(&lic, false, true),
            UpdateCheck::OpenReleasesPage
        );
        assert_eq!(
            check_for_updates_with(&lic, false, false),
            UpdateCheck::Silent
        );
    }

    #[test]
    fn expired_license_reaches_update_fail_form() {
        // A stored bypass serial verifies Expired (not OK) -> prompt.
        // The ExpiredLicense branch needs OK + expired serial-expiry;
        // with the stub probe unreachable anyway, this pins the guard.
        let lic = LicenseState::new("jane", "AAAA-BBBB-CCCC-DDDD");
        assert_eq!(
            check_for_updates_with(&lic, true, true),
            UpdateCheck::NewVersionPrompt
        );
    }

    #[test]
    fn update_prompt_choices() {
        let mut settings = Settings {
            check_for_updates: true,
            ..Default::default()
        };
        // Yes -> show UpdateProgress (download itself is stubbed).
        assert!(apply_update_prompt(UpdatePromptChoice::Yes, &mut settings));
        assert!(settings.check_for_updates);
        // No -> nothing.
        assert!(!apply_update_prompt(UpdatePromptChoice::No, &mut settings));
        assert!(settings.check_for_updates);
        // Cancel -> Settings.CheckForUpdates = false.
        assert!(!apply_update_prompt(
            UpdatePromptChoice::Cancel,
            &mut settings
        ));
        assert!(!settings.check_for_updates);
    }
}
