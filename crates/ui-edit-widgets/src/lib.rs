//! Slint-generated code for the edit_dialog_base + edit1/edit2
//! Edit*Form dialogs (BUILD-1 split). Generated-only: no handwritten
//! logic lives here. The edit3/edit4 dialogs live in the sibling
//! openrecorder-ui-edit34-widgets crate: with all 40 entry points in
//! one crate, adding a Timer to a shared widget (the NumericUpDown
//! hold-to-repeat) pushed rustc over the 6 GB cap of small machines.
//! `openrecorder-ui` re-exports everything below, keeping
//! `crate::EditMouseForm` and friends working unchanged.
//!
//! Each generated file is included at the crate root: the entry
//! points have unique component names, so no module wrappers needed.

include!(concat!(env!("OUT_DIR"), "/edit_dialog_base.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_mouse.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_keyboard.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_delay.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_wait_for_window.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_wait_for_user.rs"));
include!(concat!(env!("OUT_DIR"), "/edit1_wait_process.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_file_open.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_copy_file.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_del_file.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_file_exists.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_close_window.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_switch_to_window.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_move_wnd.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_window_exists.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_wnd_in_focus.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_if_process.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_set_clip.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_incr_clip.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_type_text.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_type_date.rs"));
include!(concat!(env!("OUT_DIR"), "/edit2_type_envir.rs"));
