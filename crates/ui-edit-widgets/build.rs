// Generated-only crate: compile the Edit*Form dialog .slint entry
// points (sources live in ../ui/ui/, shared with the misc/launcher
// dialogs that import edit_dialog_base.slint). See Cargo.toml.
fn main() {
    println!("cargo:rerun-if-changed=../ui/ui/edit_dialog_base.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialog_caption.slint");
    println!("cargo:rerun-if-changed=../ui/ui/caption_button.slint");
    println!("cargo:rerun-if-changed=../ui/ui/dialogs");
    // edit1_keyboard.slint imports the HotkeyControl widget.
    println!("cargo:rerun-if-changed=../ui/src/hotkey_control.slint");
    slint_build::compile("../ui/ui/edit_dialog_base.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit1_mouse.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit1_keyboard.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit1_delay.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit1_wait_for_window.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit1_wait_for_user.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit1_wait_process.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_file_open.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_copy_file.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_del_file.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_if_file_exists.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_close_window.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_switch_to_window.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_move_wnd.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_if_window_exists.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_if_wnd_in_focus.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_if_process.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_set_clip.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_incr_clip.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_type_text.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_type_date.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit2_type_envir.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit3_find_pixel.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit3_if_pixel.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit3_if_pixel_found.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit3_find_image.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit3_if_image.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_if_message.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_if_clip.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_if_cur_iter.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_repeat.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_goto.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_label.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_comment.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_shutdown.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_ras.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_message_box.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_url.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_play_macro.slint").unwrap();
    slint_build::compile("../ui/ui/dialogs/edit4_csharp.slint").unwrap();
}
