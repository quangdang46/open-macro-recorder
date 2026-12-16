// Generated-only crate: compile the main-window-group .slint entry
// points (sources live in ../ui/ui/, hotkey_control.slint in
// ../ui/src/). See Cargo.toml.
//
// Only Window entry points are compiled standalone. The widget-only
// files main_window.slint imports (palette_rail, menus, command_list,
// context_menu, caption_button, menu_strip, hotkey_control) are NOT
// compiled as entries: their exported non-Window components only
// exist for .slint imports, no Rust code uses their standalone
// generated modules (the structs Rust needs — PaletteEntry,
// CommandRow, ContextMenuItem, ... — arrive via main_window.rs), and
// compiling them standalone only produced slint-build "exported
// component doesn't inherit Window" warnings.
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
    slint_build::compile("../ui/ui/main_window.slint").unwrap();
    // PlaybackForm/RecordForm borderless strips. Each is a top-level
    // Window; PlaybackStrip/RecordStrip names are unique.
    slint_build::compile("../ui/ui/playback_strip.slint").unwrap();
    slint_build::compile("../ui/ui/record_strip.slint").unwrap();
}
