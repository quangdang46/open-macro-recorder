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
