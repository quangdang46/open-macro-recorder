//! Slint-generated code for the main window group (BUILD-1 split,
//! step 2). Generated-only: no handwritten logic lives here.
//! `openrecorder-ui` re-exports everything below, keeping
//! `crate::MainWindow`, `crate::palette_widget` and friends working
//! unchanged in the handwritten glue.
//!
//! Name collisions handled by wrapping the colliding entry points in
//! modules, exactly as they were wrapped in `openrecorder-ui`:
//! - `palette_rail.slint` and `main_window.slint` both export
//!   `PaletteEntry`/`PaletteChild`
//! - `menus.slint` exports `MenuRow`, which `main_window.slint` also
//!   defines
//! - `command_list.slint` exports `CommandList`/`CommandRow`;
//!   `CommandRow` is re-exported publicly by `main_window.rs` (it is a
//!   MainWindow property type), so the standalone generated file is
//!   wrapped here. `CommandRow` at this crate's root (the type
//!   `MainWindow.command_rows` expects) comes from `main_window.rs`.
//! - `context_menu.slint` exports
//!   `ContextMenuItem`/`ContextMenuSubItem`/`ContextMenuLeaf`, which
//!   `main_window.slint` also re-exports (the `context-menu-items`
//!   property type); the standalone generated file is wrapped here.
//! Every other generated file has a unique component namespace and is
//! included at the crate root.

include!(concat!(env!("OUT_DIR"), "/hotkey_control.rs"));

pub mod palette_widget {
    include!(concat!(env!("OUT_DIR"), "/palette_rail.rs"));
}

pub mod menus_widget {
    include!(concat!(env!("OUT_DIR"), "/menus.rs"));
}

pub mod command_list_widget {
    include!(concat!(env!("OUT_DIR"), "/command_list.rs"));
}

pub mod context_menu_widget {
    include!(concat!(env!("OUT_DIR"), "/context_menu.rs"));
}

include!(concat!(env!("OUT_DIR"), "/main_window.rs"));
include!(concat!(env!("OUT_DIR"), "/playback_strip.rs"));
include!(concat!(env!("OUT_DIR"), "/record_strip.rs"));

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
    fn no_panicking_stdio_macros_in_ui_main_widgets_sources() {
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
