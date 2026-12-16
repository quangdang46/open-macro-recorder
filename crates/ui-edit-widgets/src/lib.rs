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

#[cfg(test)]
mod stdio_panic_guard {
    /// `println!`/`eprintln!`/`print!`/`eprint!` panic when the write
    /// fails — broken pipe, full disk, closed log pipe under cron.
    /// This is a generated-only crate: no handwritten diagnostic
    /// belongs here at all (informational lines live in
    /// `openrecorder-ui` behind the lossy engine
    /// `out_line!`/`err_line!`); this guard keeps a future edit from
    /// sneaking one in, mirroring the ui/engine/app guards.
    /// `build.rs` is exempt by construction: only `src/` is scanned,
    /// and cargo directives need `println!`. The Slint-generated
    /// code included from `OUT_DIR` is not scanned.
    #[test]
    fn no_panicking_stdio_macros_in_ui_edit_widgets_sources() {
        // Tokens built with concat! so this guard does not flag itself.
        let macros = [
            concat!("print", "ln!("),
            concat!("eprint", "ln!("),
            concat!("print", "!("),
            concat!("eprint", "!("),
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src];
        let mut offenders = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//") {
                            continue;
                        }
                        for m in macros {
                            let mut from = 0;
                            while let Some(at) = line[from..].find(m) {
                                let at = from + at;
                                // Word boundary: `my_println!(` or a
                                // path-qualified lookalike is not the
                                // std macro.
                                let before_ok = at == 0
                                    || !matches!(
                                        line.as_bytes()[at - 1],
                                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':'
                                    );
                                if before_ok {
                                    offenders.push(format!("{}:{}", path.display(), i + 1));
                                }
                                from = at + m.len();
                            }
                        }
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "panicking stdio macros in generated-only crate (diagnostics belong in openrecorder-ui via out_line!/err_line!): {offenders:?}"
        );
    }
}
