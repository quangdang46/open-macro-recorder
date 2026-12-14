// Generated-only crate: compile the edit3/edit4 Edit*Form dialog .slint entry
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
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit3_find_pixel.slint");
    slint_build::compile("../ui/ui/dialogs/edit3_find_pixel.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit3_if_pixel.slint");
    slint_build::compile("../ui/ui/dialogs/edit3_if_pixel.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit3_if_pixel_found.slint");
    slint_build::compile("../ui/ui/dialogs/edit3_if_pixel_found.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit3_find_image.slint");
    slint_build::compile("../ui/ui/dialogs/edit3_find_image.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit3_if_image.slint");
    slint_build::compile("../ui/ui/dialogs/edit3_if_image.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_if_message.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_if_message.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_if_clip.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_if_clip.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_if_cur_iter.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_if_cur_iter.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_repeat.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_repeat.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_goto.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_goto.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_label.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_label.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_comment.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_comment.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_shutdown.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_shutdown.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_ras.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_ras.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_message_box.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_message_box.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_url.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_url.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_play_macro.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_play_macro.slint").unwrap();
    println!("cargo:rerun-if-changed=../ui/ui/dialogs/edit4_csharp.slint");
    slint_build::compile("../ui/ui/dialogs/edit4_csharp.slint").unwrap();
}
