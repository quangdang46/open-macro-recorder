//! Slint-generated code for the misc dialogs and the launcher window
//! (BUILD-1 split, step 2). Generated-only: no handwritten logic lives
//! here. `openrecorder-ui` re-exports everything below, keeping
//! `crate::WelcomeForm`, `crate::LauncherWindow` and friends working
//! unchanged in the dialog/launcher glue.
//!
//! Each generated file is included at the crate root, exactly as it
//! was in `openrecorder-ui`: the 16 entry points (13 misc dialogs +
//! launcher window + 2 launcher dialogs) have unique component names,
//! so no module wrappers are needed.

include!(concat!(env!("OUT_DIR"), "/misc_about.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_bulk_timeouts.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_color_picker.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_exception.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_fallback_prompt.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_hotkey_bind.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_image_overlay.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_prompt.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_schedule.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_settings.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_trial.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_update_fail.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_update_progress.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_welcome.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_window.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_edit_hotkey.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_settings.rs"));

#[cfg(test)]
mod tests {
    use super::SettingsForm;

    /// WinForms `grpMouse.Enabled = false` disables every child
    /// effectively, even though the radio pair's own `Enabled` flag is
    /// frozen at its Load-time value (`mouse-radios-enabled`, seeded
    /// once by the shell). Unchecking "Record mouse" after loading
    /// with it checked must therefore disable the clicks-only /
    /// movement radios too — the Slint `GroupBoxPanel` only grays
    /// its caption, so the radios bind the effective flag. Loading
    /// with mouse recording off keeps the radios disabled even
    /// after checking the box: the frozen-flag quirk.
    #[test]
    fn mouse_radios_disabled_when_record_mouse_unchecked() {
        let form = SettingsForm::new().expect("settings form");
        // Loaded with "Record mouse" checked: radios enabled.
        form.set_mouse_radios_enabled(true);
        form.set_enable_mouse_rec(true);
        assert!(form.get_mouse_radios_effective_enabled());
        // Uncheck "Record mouse": grpMouse disables, radios follow.
        form.set_enable_mouse_rec(false);
        assert!(
            !form.get_mouse_radios_effective_enabled(),
            "radios stay enabled while Record mouse is unchecked"
        );
        // Loaded unchecked, then checked: frozen flag keeps them off.
        form.set_mouse_radios_enabled(false);
        form.set_enable_mouse_rec(true);
        assert!(!form.get_mouse_radios_effective_enabled());
    }
}
