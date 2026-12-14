// NOTE: `slint::include_modules!()` cannot be used here: slint-build emits
// `SLINT_INCLUDE_GENERATED` once per `compile()` call and only the last one
// wins, so with several `.slint` entry points it would silently drop the
// others. Include each generated file explicitly instead.
// (That note now applies inside each generated-only crate; see
// crates/ui-main-widgets/src/lib.rs for the name-collision wrappers.)

// All Slint-generated code lives in generated-only crates (BUILD-1
// split): main window group in openrecorder-ui-main-widgets, Edit*Form
// dialogs in openrecorder-ui-edit-widgets, misc dialogs + launcher in
// openrecorder-ui-misc-widgets. Re-exported here so `crate::MainWindow`,
// `crate::palette_widget`, `crate::EditMouseForm`, `crate::WelcomeForm`
// etc. resolve as they did when the generated files were include!d at
// this crate root. The name-collision module wrappers
// (palette_widget/menus_widget/command_list_widget/context_menu_widget)
// live in openrecorder-ui-main-widgets; see its lib.rs.
pub use openrecorder_ui_edit_widgets::*;
pub use openrecorder_ui_main_widgets::*;
pub use openrecorder_ui_misc_widgets::*;

#[cfg(target_os = "macos")]
pub mod chrome_monitor;
pub mod command_list;
pub mod context_menu;
pub mod context_nav;
pub mod dialog_shell;
pub mod dialogs_edit1;
pub mod dialogs_edit2;
pub mod dialogs_edit3;
pub mod dialogs_edit4;
pub mod dialogs_misc;
pub mod edit_flow;
pub mod fallback_prompt;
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
pub mod palette;
pub mod popup_nav;
pub mod record_play;
pub(crate) mod record_tap;
pub mod strips;
pub mod tray;
