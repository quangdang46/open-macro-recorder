//! Slint-generated code for the Edit*Form dialogs (BUILD-1 split,
//! step 1). Generated-only: no handwritten logic lives here, so this
//! crate can be type-checked on memory-capped machines where the full
//! `openrecorder-ui` crate OOM-kills rustc. `openrecorder-ui`
//! re-exports everything below, keeping `crate::EditMouseForm` and
//! friends working unchanged in the dialog glue.
//!
//! Each generated file is included at the crate root, exactly as it
//! was in `openrecorder-ui`: the 40 entry points (edit_dialog_base +
//! 39 edit dialogs) have unique component names, so no module
//! wrappers are needed.

include!(concat!(env!("OUT_DIR"), "/edit_dialog_base.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_delay.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_keyboard.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_mouse.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_wait_for_user.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_wait_for_window.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_wait_process.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_close_window.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_copy_file.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_del_file.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_file_open.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_file_exists.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_process.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_window_exists.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_wnd_in_focus.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_incr_clip.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_move_wnd.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_set_clip.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_switch_to_window.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_type_date.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_type_envir.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_type_text.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_find_image.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_find_pixel.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_if_image.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_if_pixel_found.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_if_pixel.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_comment.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_csharp.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_goto.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_if_clip.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_if_cur_iter.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_if_message.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_label.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_message_box.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_play_macro.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_ras.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_repeat.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_shutdown.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_url.rs"));
