//! Whole-window UI scaling — implementation lives in
//! `openrecorder_app::ui_scale` so the compiled runner's
//! strip/prompt windows (created in `crates/app`, which cannot
//! depend on this crate) apply the identical rule. Re-exported here
//! so the recorder/launcher call sites keep their path.

pub use openrecorder_app::ui_scale::{apply_ui_scale, ui_scale_outcome, UiScaleOutcome};
