// Generated-only crate: compile the misc-dialog + launcher .slint entry
// points (sources live in ../ui/ui/). See Cargo.toml.
fn main() {
    println!("cargo:rerun-if-changed=../ui/ui/dialogs");
    println!("cargo:rerun-if-changed=../ui/ui/launcher_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/edit_dialog_base.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_caption.slint");
    println!("cargo:rerun-if-changed=../ui/ui/caption_button.slint");
    println!("cargo:rerun-if-changed=../ui/src/hotkey_control.slint");
    slint_build::compile("../ui/ui/dialogs/misc_welcome.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_settings.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_schedule.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_bulk_timeouts.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_prompt.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_about.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_trial.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_update_progress.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_update_fail.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_exception.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_fallback_prompt.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_color_picker.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_image_overlay.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/misc_hotkey_bind.slint").unwrap();
    slint_build::compile("../ui/ui/launcher_window.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/launcher_edit_hotkey.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/launcher_settings.slint").unwrap();
}
