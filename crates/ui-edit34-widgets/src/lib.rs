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
    fn no_panicking_stdio_macros_in_ui_edit34_widgets_sources() {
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
