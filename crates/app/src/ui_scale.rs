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
//! negative, NaN/inf, or an absurd extreme — e.g. exported blank
//! by a launcher script, or a percent like `150` typed where a
//! factor was meant) must not silently veto the setting, so it is
//! replaced/removed.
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

/// Widest env override honoured as an operator's deliberate choice.
/// A decade either way already exceeds every real display scale
/// (native DPI tops out near 5x; the Settings spin allows 0.5..=3)
/// while keeping the largest window's physical size allocatable.
/// Beyond it the value is garbage in effect, however finite: the
/// backend only filters `> 0`, so `150` (a percent typed as a
/// factor) or `1e30` would request a window tens of thousands of
/// pixels across — surface allocation failure or an unusable
/// off-screen window — and `0.001` collapses every window to a
/// few pixels. Neither can be recovered from inside the app, so
/// both are treated like any other unusable value.
const ENV_SCALE_MIN: f32 = 0.1;
const ENV_SCALE_MAX: f32 = 10.0;

/// Whether an inherited env value is a scale factor the backend can
/// actually use: a finite number inside [`ENV_SCALE_MIN`]..=
/// [`ENV_SCALE_MAX`]. Surrounding whitespace is tolerated (shell
/// exports often carry it) — but only because [`apply_ui_scale`]
/// rewrites the value trimmed: the backend's own bare
/// `parse::<f32>()` rejects padding, so leaving a padded value in
/// place would veto the persisted setting and still open at
/// native DPI.
fn env_override_usable(raw: &str) -> bool {
    raw.trim()
        .parse::<f32>()
        .is_ok_and(|v| (ENV_SCALE_MIN..=ENV_SCALE_MAX).contains(&v))
}

/// The factor safe to export, or `None` for one the backend cannot
/// use (NaN, infinite, zero, negative). `Settings::ui_scale_factor`
/// already clamps to 0.5..=3.0; this keeps the export safe for any
/// caller, since a present-but-unusable env var also suppresses
/// the backend's DPI-change handling. Finite extremes clamp to the
/// same 50%..=300% range the Settings spin allows.
fn normalized_factor(factor: f32) -> Option<f32> {
    (factor.is_finite() && factor > 0.0).then(|| factor.clamp(0.5, 3.0))
}

/// Pure decision: given the persisted factor and the inherited env
/// value, what should happen. Split out so the precedence rules are
/// testable without mutating process env in parallel tests.
pub fn ui_scale_outcome(factor: f32, env: Option<&str>) -> UiScaleOutcome {
    if env.is_some_and(env_override_usable) {
        UiScaleOutcome::EnvOverride
    } else if normalized_factor(factor).is_none_or(|f| f == 1.0) {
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
    // `var_os`, not `var`: a non-UTF-8 value is present-but-unusable
    // garbage and must be removed/replaced like any other, not
    // mistaken for "unset".
    let env_os = std::env::var_os(SCALE_ENV);
    let env = env_os.as_deref().and_then(|v| v.to_str());
    let outcome = ui_scale_outcome(factor, env);
    match outcome {
        UiScaleOutcome::Applied => {
            // Before the event loop / first window; no worker thread
            // reads the environment concurrently at this point in
            // any of the three entry points. `Applied` implies a
            // normalized factor exists.
            if let Some(factor) = normalized_factor(factor) {
                std::env::set_var(SCALE_ENV, factor.to_string());
            }
        }
        UiScaleOutcome::Native if env_os.is_some() => {
            // Present but unusable (a usable one is EnvOverride):
            // drop it so the backend falls back to native DPI
            // instead of parsing garbage.
            std::env::remove_var(SCALE_ENV);
        }
        UiScaleOutcome::EnvOverride => {
            // Rewrite a whitespace-padded override trimmed so the
            // backend's bare float parse accepts the operator's
            // value instead of silently ignoring it.
            if let Some(raw) = env {
                let trimmed = raw.trim();
                if trimmed != raw {
                    std::env::set_var(SCALE_ENV, trimmed);
                }
            }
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
        // An explicit extreme override still wins up to the sanity
        // bound: it is the operator's deliberate choice, not
        // garbage. The bound itself is inclusive both ways.
        assert_eq!(
            ui_scale_outcome(1.5, Some("10")),
            UiScaleOutcome::EnvOverride
        );
        assert_eq!(
            ui_scale_outcome(1.5, Some("0.1")),
            UiScaleOutcome::EnvOverride
        );
    }

    #[test]
    fn absurd_env_extremes_do_not_veto_setting() {
        // Finite but unusable: the backend only filters `> 0`, so
        // honouring these would open a window tens of thousands of
        // pixels across (`150` is a percent typed as a factor) or
        // a few pixels wide, with no way to recover from inside
        // the app. They fall back to the setting / native DPI
        // like any other unusable value.
        for raw in ["10.1", "150", "1e30", "0.099", "0.001", "1e-30"] {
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
    fn env_parse_forms_match_backend() {
        // The backend parses with a bare `parse::<f32>()`, so the
        // forms it accepts must win here too (after the trim
        // rewrite), and the forms it rejects must not veto.
        for raw in ["+1.5", ".5", "5.", "15e-1"] {
            assert_eq!(
                ui_scale_outcome(1.0, Some(raw)),
                UiScaleOutcome::EnvOverride,
                "env {raw:?}"
            );
        }
        // `infinity`/`1e999` parse to inf and `1e-999` underflows
        // to zero; comma decimals, underscores and hex never parse.
        for raw in ["infinity", "+inf", "1e999", "1e-999", "1,5", "1_5", "0x10"] {
            assert_eq!(
                ui_scale_outcome(1.5, Some(raw)),
                UiScaleOutcome::Applied,
                "env {raw:?}"
            );
        }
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
    fn unusable_factor_is_native_not_exported() {
        // `Settings::ui_scale_factor` clamps to 0.5..=3.0, but the
        // decision must never export a factor the backend cannot
        // use: NaN/inf/zero/negative would leave a present-but-dead
        // env var that also suppresses the backend's DPI-change
        // handling. Extreme finite factors clamp to the same
        // 50%..=300% range the Settings spin allows.
        for factor in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -1.5] {
            assert_eq!(
                ui_scale_outcome(factor, None),
                UiScaleOutcome::Native,
                "factor {factor}"
            );
        }
        assert_eq!(normalized_factor(f32::NAN), None);
        assert_eq!(normalized_factor(0.0), None);
        assert_eq!(normalized_factor(-2.0), None);
        assert_eq!(normalized_factor(0.1), Some(0.5));
        assert_eq!(normalized_factor(10.0), Some(3.0));
        assert_eq!(normalized_factor(1.5), Some(1.5));
        // Clamp bounds are inclusive and in-range values pass
        // through unrounded, so the exported string round-trips.
        assert_eq!(normalized_factor(0.5), Some(0.5));
        assert_eq!(normalized_factor(3.0), Some(3.0));
        assert_eq!(normalized_factor(2.99), Some(2.99));
        assert_eq!(ui_scale_outcome(10.0, None), UiScaleOutcome::Applied);
    }

    #[test]
    fn apply_normalizes_whitespace_padded_env_override() {
        // The winit backend parses the env var with a bare
        // `parse::<f32>()`, which rejects surrounding whitespace:
        // a padded-but-usable override must be rewritten trimmed,
        // or the backend ignores it AND the persisted setting was
        // vetoed — the window silently opens at native DPI.
        // Sole env-mutating test in this module; restores after.
        let settings = openrecorder_engine::Settings {
            ui_scale_percent: 150,
            ..Default::default()
        };
        std::env::set_var(SCALE_ENV, " 1.25 ");
        let outcome = apply_ui_scale(&settings);
        let after = std::env::var(SCALE_ENV).ok();
        std::env::remove_var(SCALE_ENV);
        assert_eq!(outcome, UiScaleOutcome::EnvOverride);
        assert_eq!(after.as_deref(), Some("1.25"));

        // An absurd extreme is replaced by the persisted factor,
        // not left for the backend to open an unusable window.
        std::env::set_var(SCALE_ENV, "150");
        let outcome = apply_ui_scale(&settings);
        let after = std::env::var(SCALE_ENV).ok();
        std::env::remove_var(SCALE_ENV);
        assert_eq!(outcome, UiScaleOutcome::Applied);
        assert_eq!(after.as_deref(), Some("1.5"));

        // At the 100% default an absurd extreme is removed
        // outright so the backend uses native DPI.
        let native = openrecorder_engine::Settings::default();
        std::env::set_var(SCALE_ENV, "0.001");
        let outcome = apply_ui_scale(&native);
        let after = std::env::var_os(SCALE_ENV);
        std::env::remove_var(SCALE_ENV);
        assert_eq!(outcome, UiScaleOutcome::Native);
        assert_eq!(after, None);

        // A non-UTF-8 value is present-but-unusable garbage, not
        // "unset": it is replaced like any other bad value.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            std::env::set_var(SCALE_ENV, std::ffi::OsStr::from_bytes(&[0xff, b'2']));
            let outcome = apply_ui_scale(&settings);
            let after = std::env::var(SCALE_ENV).ok();
            std::env::remove_var(SCALE_ENV);
            assert_eq!(outcome, UiScaleOutcome::Applied);
            assert_eq!(after.as_deref(), Some("1.5"));
        }
    }

    #[test]
    fn non_default_scale_applies() {
        assert_eq!(ui_scale_outcome(1.5, None), UiScaleOutcome::Applied);
        assert_eq!(ui_scale_outcome(0.5, None), UiScaleOutcome::Applied);
        assert_eq!(ui_scale_outcome(3.0, None), UiScaleOutcome::Applied);
    }
}
