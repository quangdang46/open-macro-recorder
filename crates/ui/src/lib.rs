// NOTE: `slint::include_modules!()` cannot be used here: slint-build emits
// `SLINT_INCLUDE_GENERATED` once per `compile()` call and only the last one
// wins, so with several `.slint` entry points it would silently drop the
// others. Include each generated file explicitly instead.
// (That note now applies inside each generated-only crate.)

// All Slint-generated code lives in generated-only crates (BUILD-1
// split): main window group in openrecorder-ui-main-widgets, Edit*Form
// dialogs in openrecorder-ui-edit-widgets + -edit34-widgets, misc
// dialogs + launcher in
// openrecorder-ui-misc-widgets. Re-exported here so `crate::MainWindow`,
// `crate::EditMouseForm`, `crate::WelcomeForm` etc. resolve as they
// did when the generated files were include!d at this crate root.
pub use openrecorder_ui_edit34_widgets::*;
pub use openrecorder_ui_edit_widgets::*;
pub use openrecorder_ui_main_widgets::*;
pub use openrecorder_ui_misc_widgets::*;

#[cfg(target_os = "macos")]
pub mod chrome_monitor;
pub mod command_list;
pub(crate) mod config_dir;
pub mod context_menu;
pub mod context_nav;
pub mod dialog_shell;
pub(crate) mod dialog_text;
pub use dialog_text::{bounded_display_line, bounded_error_line, bounded_title_path_line};
pub mod dialogs_edit1;
pub mod dialogs_edit2;
pub mod dialogs_edit3;
pub mod dialogs_edit4;
pub mod dialogs_misc;
pub mod dock_reopen;
pub mod edit_flow;
pub mod fallback_prompt;
pub mod file_drop;
pub mod file_watch;
pub mod fonts;
pub mod hotkey;
pub mod icons;
pub mod insert_spec;
pub mod launcher;
pub mod launcher_dialogs;
pub mod launcher_runtime;
pub mod licensing;
pub mod menu_nav;
pub mod open_documents;
pub mod palette;
pub mod popup_nav;
pub mod record_play;
pub(crate) mod record_tap;
pub mod strips;
pub mod tray;
pub mod ui_scale;
/// Shared UI-thread harness for component tests. `cfg(test)` covers
/// the lib's own tests; the bin tests reach it through the
/// `ui-test-harness` feature, enabled only by the self
/// dev-dependency, so production builds never include it.
#[cfg(any(test, feature = "ui-test-harness"))]
#[doc(hidden)]
pub mod ui_test_harness;

#[cfg(test)]
mod stdio_panic_guard {
    /// `println!`/`eprintln!` panic when stderr/stdout is a broken
    /// pipe or a full disk. The GUI is routinely launched from a
    /// terminal (or a log pipe) that can go away mid-session; the
    /// first diagnostic after that — "cannot persist settings",
    /// "cannot load …", tray unavailable — must not panic inside a
    /// Slint callback and take the unsaved macro with it. Every
    /// informational line in this crate goes through the engine's
    /// lossy `out_line!`/`err_line!` instead.
    #[test]
    fn no_panicking_stdio_macros_in_ui_sources() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![src.clone(), src.join("bin")];
        let mut offenders = Vec::new();
        while let Some(dir) = files.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        let line = line.trim_start();
                        if ["println!(", "eprintln!(", "print!(", "eprint!("]
                            .iter()
                            .any(|m| line.starts_with(m))
                        {
                            offenders.push(format!("{}:{}", path.display(), i + 1));
                        }
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "panicking stdio macros remain (use openrecorder_engine::err_line!/out_line!): {offenders:?}"
        );
    }
}
