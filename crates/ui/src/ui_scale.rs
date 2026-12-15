//! Whole-window UI scaling for accessibility.
//!
//! Every dialog is an absolute-pixel layout with fixed 11 px text
//! (1116 `x:`/`y:` properties across the dialog `.slint` files, two
//! layout containers), so growing only the font clips labels — the
//! layouts have no elastic space to absorb larger text. Scaling the
//! whole window instead keeps every logical coordinate identical and
//! cannot overflow: text, controls and window grow together, exactly
//! like a higher-DPI display.
//!
//! Slint's winit backend reads `SLINT_SCALE_FACTOR` when each window
//! is created and then reports it as the window's `scale_factor()`,
//! so existing physical/logical conversions keep working. The
//! setting therefore has to be applied before the first window is
//! created, and takes effect on the next launch. An explicit
//! `SLINT_SCALE_FACTOR` in the environment always wins over the
//! persisted setting.

/// Env var the winit backend honours as a scale-factor override.
const SCALE_ENV: &str = "SLINT_SCALE_FACTOR";

/// What [`apply_ui_scale`] decided, for tests and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiScaleOutcome {
    /// Setting is 100%: environment left untouched, native DPI.
    Native,
    /// `SLINT_SCALE_FACTOR` was already set; it wins.
    EnvOverride,
    /// The persisted factor was exported for window creation.
    Applied,
}

/// Pure decision: given the clamped factor and whether the env var is
/// already present, what should happen. Split out so the precedence
/// rules are testable without mutating process env in parallel tests.
pub fn ui_scale_outcome(factor: f32, env_present: bool) -> UiScaleOutcome {
    if env_present {
        UiScaleOutcome::EnvOverride
    } else if factor == 1.0 {
        UiScaleOutcome::Native
    } else {
        UiScaleOutcome::Applied
    }
}

/// Export the persisted UI scale for subsequently created windows.
/// Call once at startup, before creating any window. At the 100%
/// default this is a no-op, so existing installs are unaffected.
pub fn apply_ui_scale(settings: &openrecorder_engine::Settings) -> UiScaleOutcome {
    let factor = settings.ui_scale_factor();
    let outcome = ui_scale_outcome(factor, std::env::var_os(SCALE_ENV).is_some());
    if outcome == UiScaleOutcome::Applied {
        // Single-threaded startup, before the event loop or any
        // worker thread reads the environment.
        std::env::set_var(SCALE_ENV, factor.to_string());
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins_over_setting() {
        assert_eq!(ui_scale_outcome(1.5, true), UiScaleOutcome::EnvOverride);
        assert_eq!(ui_scale_outcome(1.0, true), UiScaleOutcome::EnvOverride);
    }

    #[test]
    fn default_scale_leaves_env_untouched() {
        assert_eq!(ui_scale_outcome(1.0, false), UiScaleOutcome::Native);
    }

    #[test]
    fn non_default_scale_applies() {
        assert_eq!(ui_scale_outcome(1.5, false), UiScaleOutcome::Applied);
        assert_eq!(ui_scale_outcome(0.5, false), UiScaleOutcome::Applied);
        assert_eq!(ui_scale_outcome(3.0, false), UiScaleOutcome::Applied);
    }
}
