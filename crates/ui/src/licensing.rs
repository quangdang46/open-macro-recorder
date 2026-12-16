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
//! URL). See [`RegisterFeedback`] / [`trial_register_feedback`].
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
            Some(self.email.as_str())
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
            Some(path) if !path.is_empty() => format!("OpenMacroRecorder - {path}"),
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
        about_description_text(self.registered_user())
    }

    /// `LicenseChecker.VerifySerialNumber()` mapped onto the UI enum:
    /// empty stored credentials -> `NotRegistered` (the stub's name for
    /// "nothing stored"), signature/format failure -> `Invalid`, expiry
    /// -> `Expired`, success -> `Ok`.
    pub fn verify_serial(&self) -> LicenseVerify {
        if self.email.is_empty() || self.code.is_empty() {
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
    /// UI steps via [`RegisterFeedback`]).
    ///
    /// Returns `Err` when the credential write fails — the specified
    /// `regKey.SetValue`/`File.WriteAllText` throw propagates out of the
    /// click handler as an unhandled exception, so the caller surfaces
    /// it instead of reporting `Ok` for a registration that was never
    /// persisted.
    pub fn register(&self, username: &str, serial: &str) -> std::io::Result<LicenseVerify> {
        let username = username.trim();
        let serial = serial.trim();
        // `VerifySerialNumber(user, serial)` rejects empty credentials
        // before the bypass regex can match the serial alone.
        match eng::verify_credentials(username, serial) {
            eng::VerifyResult::Ok => {
                let record = LicenseRecord {
                    email: username.to_string(),
                    code: serial.to_string(),
                };
                settings_store::save_license(&record)?;
                Ok(LicenseVerify::Ok)
            }
            eng::VerifyResult::Expired => Ok(LicenseVerify::Expired),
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
        let serial_expired = self.verify_serial() == LicenseVerify::Expired;
        let days_left = if serial_expired {
            0
        } else {
            self.trial_days_left()
        };
        trial_view(days_left, serial_expired)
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
        Some(user) => format!(" (licensed to {user})"),
        None => " (UNLICENSED)".to_string(),
    }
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
/// The shell applies [`trial_register_feedback`] for those.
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
