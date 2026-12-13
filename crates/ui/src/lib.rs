// NOTE: `slint::include_modules!()` cannot be used here: slint-build emits
// `SLINT_INCLUDE_GENERATED` once per `compile()` call and only the last one
// wins, so with several `.slint` entry points it would silently drop the
// others. Include each generated file explicitly instead.
//
// Name collisions handled by wrapping the colliding entry points in modules:
// - `ui/palette_rail.slint` and `ui/main_window.slint` both export
//   `PaletteEntry`/`PaletteChild`
// - `ui/menus.slint` exports `MenuRow`, which `main_window.slint` also defines
// - `ui/command_list.slint` exports `CommandList`/`CommandRow`; `CommandRow`
//   is re-exported publicly by `main_window.rs` (it is a MainWindow property
//   type), so the standalone generated file is wrapped here. `crate::CommandRow`
//   (the type `MainWindow.command_rows` expects) comes from `main_window.rs`;
//   `command_list.rs` glue builds those.
// - `ui/context_menu.slint` exports `ContextMenuItem`/`ContextMenuSubItem`/
//   `ContextMenuLeaf`, which `main_window.slint` also re-exports (the
//   `context-menu-items` property type); the standalone generated file is
//   wrapped here. `crate::ContextMenuItem` (what `MainWindow` expects)
//   comes from `main_window.rs`; `context_menu.rs` glue builds those.
// Every other generated file has a unique component namespace and is included
// at the crate root so `openrecorder_ui::<Component>` resolves directly.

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
// Edit*Form dialogs + edit_dialog_base: generated code split into
// openrecorder-ui-edit-widgets (BUILD-1, step 1) and re-exported
// here so `crate::EditMouseForm` etc. resolve as before.
pub use openrecorder_ui_edit_widgets::*;
include!(concat!(env!("OUT_DIR"), "/misc_about.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_bulk_timeouts.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_color_picker.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_exception.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_hotkey_bind.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_image_overlay.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_prompt.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_schedule.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_settings.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_trial.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_update_fail.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_update_progress.rs"));
include!(concat!(env!("OUT_DIR"), "/misc_welcome.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_window.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_edit_hotkey.rs"));
include!(concat!(env!("OUT_DIR"), "/launcher_settings.rs"));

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
pub mod file_watch;
pub mod fonts;
pub mod hotkey;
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
