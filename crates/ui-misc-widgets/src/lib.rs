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
