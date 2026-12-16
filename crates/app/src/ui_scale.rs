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
//! created, and takes effect on the next launch. A usable
//! `SLINT_SCALE_FACTOR` in the environment always wins over the
//! persisted setting; an unusable one (empty, non-numeric, zero,
//! negative, NaN/inf — e.g. exported blank by a launcher script)
//! must not silently veto the setting, so it is replaced/removed.
//!
//! Lives in `crates/app`, not `crates/ui`, because the compiled
//! runner's strip/prompt windows are created here and cannot depend
//! on the UI crate; the recorder and launcher re-export this module
//! so every window-creating process applies the same rule. Note the
//! factor is absolute, not multiplied by the display's native DPI:
//! `SLINT_SCALE_FACTOR` replaces the winit scale factor outright.

/// Env var the winit backend honours as a scale-factor override.
const SCALE_ENV: &str = "SLINT_SCALE_FACTOR";

/// What [`apply_ui_scale`] decided, for tests and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiScaleOutcome {
    /// Setting is 100%: no factor exported, native DPI. (An
    /// unusable pre-existing env value is removed so the backend
    /// does not choke on it.)
    Native,
    /// A usable `SLINT_SCALE_FACTOR` was already set; it wins.
    EnvOverride,
    /// The persisted factor was exported for window creation.
    Applied,
}

/// Whether an inherited env value is a scale factor the backend can
/// actually use: a finite, positive number. Surrounding whitespace
/// is tolerated (shell exports often carry it).
fn env_override_usable(raw: &str) -> bool {
    raw.trim()
        .parse::<f32>()
        .is_ok_and(|v| v.is_finite() && v > 0.0)
}

/// Pure decision: given the clamped factor and the inherited env
/// value, what should happen. Split out so the precedence rules are
/// testable without mutating process env in parallel tests.
pub fn ui_scale_outcome(factor: f32, env: Option<&str>) -> UiScaleOutcome {
    if env.is_some_and(env_override_usable) {
        UiScaleOutcome::EnvOverride
    } else if factor == 1.0 {
        UiScaleOutcome::Native
    } else {
        UiScaleOutcome::Applied
    }
}

/// Export the persisted UI scale for subsequently created windows.
/// Call once per process, before creating any window. At the 100%
/// default this is a no-op (bar removing an unusable inherited env
/// value), so existing installs are unaffected.
pub fn apply_ui_scale(settings: &openrecorder_engine::Settings) -> UiScaleOutcome {
    let factor = settings.ui_scale_factor();
    let env = std::env::var(SCALE_ENV).ok();
    let outcome = ui_scale_outcome(factor, env.as_deref());
    match outcome {
        UiScaleOutcome::Applied => {
            // Before the event loop / first window; no worker thread
            // reads the environment concurrently at this point in
            // any of the three entry points.
            std::env::set_var(SCALE_ENV, factor.to_string());
        }
        UiScaleOutcome::Native if env.is_some() => {
            // Present but unusable (a usable one is EnvOverride):
            // drop it so the backend falls back to native DPI
            // instead of parsing garbage.
            std::env::remove_var(SCALE_ENV);
        }
        _ => {}
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins_over_setting() {
        assert_eq!(
            ui_scale_outcome(1.5, Some("2")),
            UiScaleOutcome::EnvOverride
        );
        assert_eq!(
            ui_scale_outcome(1.0, Some("2")),
            UiScaleOutcome::EnvOverride
        );
        assert_eq!(
            ui_scale_outcome(1.5, Some(" 1.25 ")),
            UiScaleOutcome::EnvOverride
        );
        // An explicit extreme override still wins: it is the
        // operator's deliberate choice, not garbage.
        assert_eq!(
            ui_scale_outcome(1.5, Some("10")),
            UiScaleOutcome::EnvOverride
        );
    }

    #[test]
    fn unusable_env_does_not_veto_setting() {
        // Empty/blank exports, non-numeric text, and non-positive or
        // non-finite numbers cannot be honoured by the backend, so
        // the persisted setting applies (or native DPI at 100%).
        for raw in ["", " ", "abc", "1.5x", "0", "-1", "NaN", "inf", "-inf"] {
            assert_eq!(
                ui_scale_outcome(1.5, Some(raw)),
                UiScaleOutcome::Applied,
                "env {raw:?}"
            );
            assert_eq!(
                ui_scale_outcome(1.0, Some(raw)),
                UiScaleOutcome::Native,
                "env {raw:?}"
            );
        }
    }

    #[test]
    fn default_scale_leaves_env_untouched() {
        assert_eq!(ui_scale_outcome(1.0, None), UiScaleOutcome::Native);
    }

    #[test]
    fn non_default_scale_applies() {
        assert_eq!(ui_scale_outcome(1.5, None), UiScaleOutcome::Applied);
        assert_eq!(ui_scale_outcome(0.5, None), UiScaleOutcome::Applied);
        assert_eq!(ui_scale_outcome(3.0, None), UiScaleOutcome::Applied);
    }
}
