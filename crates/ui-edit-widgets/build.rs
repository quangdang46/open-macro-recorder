// Generated-only crate: compile the Edit*Form (base/edit1/edit2) dialog .slint entry
// points (sources live in ../ui/ui/, shared with the misc/launcher
// dialogs that import edit_dialog_base.slint). See Cargo.toml.
fn main() {
    // Per-file rerun-if-changed (not the whole dialogs dir): editing
    // one dialog must not rebuild the sibling widget crates. The list
    // is the exact transitive .slint import closure of the entries
    // below; keep it in sync when adding imports.
    println!("cargo:rerun-if-changed=../ui/ui/edit_dialog_base.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_caption.slint");
    println!("cargo:rerun-if-changed=../ui/ui/caption_button.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/misc_widgets.slint");
    // edit1_keyboard.slint imports the HotkeyControl widget.
    println!("cargo:rerun-if-changed=../ui/src/hotkey_control.slint");
    println!("cargo:rerun-if-changed=../ui/ui/edit_dialog_base.slint");
    // edit_dialog_base.slint is not compiled standalone: its exported
    // non-Window widgets only exist for .slint imports (every dialog
    // entry below imports it), no Rust code uses the standalone
    // generated module, and compiling it only produced slint-build
    // "exported component doesn't inherit Window" warnings.
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit1_mouse.slint");
    slint_build::compile("../ui/ui/dialogs/edit1_mouse.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit1_keyboard.slint");
    slint_build::compile("../ui/ui/dialogs/edit1_keyboard.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit1_delay.slint");
    slint_build::compile("../ui/ui/dialogs/edit1_delay.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit1_wait_for_window.slint");
    slint_build::compile("../ui/ui/dialogs/edit1_wait_for_window.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit1_wait_for_user.slint");
    slint_build::compile("../ui/ui/dialogs/edit1_wait_for_user.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit1_wait_process.slint");
    slint_build::compile("../ui/ui/dialogs/edit1_wait_process.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_file_open.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_file_open.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_copy_file.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_copy_file.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_del_file.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_del_file.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_if_file_exists.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_if_file_exists.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_close_window.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_close_window.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_switch_to_window.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_switch_to_window.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_move_wnd.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_move_wnd.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_if_window_exists.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_if_window_exists.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_if_wnd_in_focus.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_if_wnd_in_focus.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_if_process.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_if_process.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_set_clip.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_set_clip.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_incr_clip.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_incr_clip.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_type_text.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_type_text.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_type_date.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_type_date.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit2_type_envir.slint");
    slint_build::compile("../ui/ui/dialogs/edit2_type_envir.slint").unwrap();
}
