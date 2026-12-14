//! Slint-generated code for the edit3/edit4 Edit*Form dialogs
//! (BUILD-1 split; see openrecorder-ui-edit-widgets for why the
//! edit dialogs span two generated-only crates). Generated-only: no
//! handwritten logic lives here. `openrecorder-ui` re-exports
//! everything below, keeping `crate::EditFindPixelForm` and friends
//! working unchanged.
//!
//! Each generated file is included at the crate root: the entry
//! points have unique component names, so no module wrappers needed.

include!(concat!(env!("OUT_DIR"), "/edit3_find_pixel.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_if_pixel.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_if_pixel_found.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_find_image.rs"));
include!(concat!(env!("OUT_DIR"), "/edit3_if_image.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_if_message.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_if_clip.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_if_cur_iter.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_repeat.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_goto.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_label.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_comment.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_shutdown.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_ras.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_message_box.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_url.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_play_macro.rs"));
include!(concat!(env!("OUT_DIR"), "/edit4_csharp.rs"));
