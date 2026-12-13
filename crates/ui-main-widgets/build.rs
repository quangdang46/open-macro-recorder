// Generated-only crate: compile the main-window-group .slint entry
// points (sources live in ../ui/ui/, hotkey_control.slint in
// ../ui/src/). See Cargo.toml.
fn main() {
    println!("cargo:rerun-if-changed=../ui/src/hotkey_control.slint");
    println!("cargo:rerun-if-changed=../ui/ui/main_window.slint");
    println!("cargo:rerun-if-changed=../ui/ui/menu_strip.slint");
    println!("cargo:rerun-if-changed=../ui/ui/menus.slint");
    println!("cargo:rerun-if-changed=../ui/ui/palette_rail.slint");
    println!("cargo:rerun-if-changed=../ui/ui/command_list.slint");
    println!("cargo:rerun-if-changed=../ui/ui/context_menu.slint");
    println!("cargo:rerun-if-changed=../ui/ui/caption_button.slint");
    println!("cargo:rerun-if-changed=../ui/ui/playback_strip.slint");
    println!("cargo:rerun-if-changed=../ui/ui/record_strip.slint");
    slint_build::compile("../ui/src/hotkey_control.slint").unwrap();
    slint_build::compile("../ui/ui/menus.slint").unwrap();
    slint_build::compile("../ui/ui/palette_rail.slint").unwrap();
    // CommandList is also imported by main_window.slint (its CommandRow
    // struct lands in main_window.rs's public API); lib.rs wraps this
    // generated file in `command_list_widget` to avoid the collision.
    slint_build::compile("../ui/ui/command_list.slint").unwrap();
    // ContextMenu/ContextMenuPanel are also imported by main_window.slint
    // (its ContextMenuItem struct lands in main_window.rs's public API);
    // lib.rs wraps this generated file in `context_menu_widget`.
    slint_build::compile("../ui/ui/context_menu.slint").unwrap();
    // Compiled but not include!d (pre-existing): caption_button.slint is
    // imported by dialog_window.slint/main_window.slint, and its
    // standalone generated file was never included in openrecorder-ui.
    slint_build::compile("../ui/ui/caption_button.slint").unwrap();
    slint_build::compile("../ui/ui/main_window.slint").unwrap();
    // PlaybackForm/RecordForm borderless strips. Each is a top-level
    // Window; PlaybackStrip/RecordStrip names are unique.
    slint_build::compile("../ui/ui/playback_strip.slint").unwrap();
    slint_build::compile("../ui/ui/record_strip.slint").unwrap();
}
