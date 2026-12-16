//! Slint-generated code for the main window group (BUILD-1 split,
//! step 2). Generated-only: no handwritten logic lives here.
//! `openrecorder-ui` re-exports everything below, keeping
//! `crate::MainWindow` and friends working unchanged in the
//! handwritten glue.
//!
//! Only the Window entry points are compiled standalone (see
//! build.rs): the widget-only .slint files main_window.slint imports
//! contribute their structs (PaletteEntry, CommandRow,
//! ContextMenuItem, ...) through main_window.rs, and no Rust code
//! used their standalone generated modules.

include!(concat!(env!("OUT_DIR"), "/main_window.rs"));
include!(concat!(env!("OUT_DIR"), "/playback_strip.rs"));
include!(concat!(env!("OUT_DIR"), "/record_strip.rs"));
