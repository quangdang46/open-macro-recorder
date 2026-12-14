// Generated-only crate: compile the misc-dialog + launcher .slint entry
// points (sources live in ../ui/ui/). See Cargo.toml.
fn main() {
    // Per-file rerun-if-changed (not the whole dialogs dir): editing
    // one dialog must not rebuild the sibling widget crates. The list
    // is the exact transitive .slint import closure of the entries
    // below; keep it in sync when adding imports.
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_widgets.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/win_datetime_picker.slint");
    println!("cargo:rerun-if-changed=../ui/ui/launcher_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/edit_dialog_base.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_caption.slint");
    println!("cargo:rerun-if-changed=../ui/ui/caption_button.slint");
    println!("cargo:rerun-if-changed=../ui/src/hotkey_control.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_welcome.slint");
    slint_build::compile("../ui/ui/dialogs/misc_welcome.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_settings.slint");
    slint_build::compile("../ui/ui/dialogs/misc_settings.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_schedule.slint");
    slint_build::compile("../ui/ui/dialogs/misc_schedule.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_bulk_timeouts.slint");
    slint_build::compile("../ui/ui/dialogs/misc_bulk_timeouts.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_prompt.slint");
    slint_build::compile("../ui/ui/dialogs/misc_prompt.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_about.slint");
    slint_build::compile("../ui/ui/dialogs/misc_about.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_trial.slint");
    slint_build::compile("../ui/ui/dialogs/misc_trial.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_update_progress.slint");
    slint_build::compile("../ui/ui/dialogs/misc_update_progress.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_update_fail.slint");
    slint_build::compile("../ui/ui/dialogs/misc_update_fail.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_exception.slint");
    slint_build::compile("../ui/ui/dialogs/misc_exception.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_fallback_prompt.slint");
    slint_build::compile("../ui/ui/dialogs/misc_fallback_prompt.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_color_picker.slint");
    slint_build::compile("../ui/ui/dialogs/misc_color_picker.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_image_overlay.slint");
    slint_build::compile("../ui/ui/dialogs/misc_image_overlay.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_hotkey_bind.slint");
    slint_build::compile("../ui/ui/dialogs/misc_hotkey_bind.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/launcher_window.slint");
    slint_build::compile("../ui/ui/launcher_window.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/launcher_edit_hotkey.slint");
    slint_build::compile("../ui/ui/dialogs/launcher_edit_hotkey.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/launcher_settings.slint");
    slint_build::compile("../ui/ui/dialogs/launcher_settings.slint").unwrap();
}
