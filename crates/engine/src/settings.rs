use serde::{Deserialize, Serialize};

use crate::primitives::HotkeyModifiers;

/// Port of the `Settings` static class field set — all 37
/// values with the specified behaviour defaults, including the preserved typo in the
/// registry name (`StandartToolbar`; the JSON key is the correctly-spelled
/// `HideRecordingConfirmation` — the `HideRecordingConfimation` typo only
/// appears on the HKCU registry import path). Persistence is a separate
/// bead; this is the in-memory model only.
///
/// JSON field names use PascalCase via `rename_all` to match the specified
/// `SettingsData` JSON store. The `PausePlayKey == 19 -> P+Ctrl` migration
/// quirk belongs to the load path (settings bead), not this type.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Settings {
    // ---- playback ----
    /// 0 = infinite.
    pub number_of_playbacks: i32,
    /// Specified Settings.PlaybackSpeed (0-9).
    pub playback_speed: i32,
    pub pause_on_mouse: bool,
    pub block_input_on_playback: bool,
    pub dont_restore_mouse_position_after_playback: bool,
    pub hide_play_wnd: bool,
    /// Specified: SpeedCoefficient is 0 when true.
    pub playback_ignore_timeouts: bool,

    // ---- recording ----
    pub enable_keyboard_recording: bool,
    pub enable_mouse_recording: bool,
    pub record_mouse_moves: bool,
    pub record_mouse_offsets: bool,
    pub record_relative_mouse_coords: bool,
    pub invert_mouse_buttons: bool,
    /// `SettingsData.HideRecordingConfirmation` — correctly spelled in
    /// JSON; only the Windows registry value keeps the specified behaviour typo.
    pub hide_recording_confirmation: bool,

    // ---- hotkeys (Windows VK codes, mapped by host) ----
    pub abort_play_key: i32,
    pub pause_play_key: i32,
    pub record_key: i32,
    pub abort_play_key_mod: HotkeyModifiers,
    pub pause_play_key_mod: HotkeyModifiers,
    pub record_key_mod: HotkeyModifiers,
    pub step_by_step_play_key_mod: HotkeyModifiers,
    pub step_by_step_play_key: i32,
    pub abort_rec_key: i32,
    pub abort_rec_key_mod: HotkeyModifiers,

    // ---- UI ----
    pub auto_close_shell_open: bool,
    pub play_rec_forms_on_the_right: bool,
    pub start_maximized: bool,
    pub disable_startup_screen: bool,
    /// Hide the topmost "recording" bar.
    pub spy_mode: bool,
    pub auto_play_shell_open: bool,
    /// Specified spelling "StandartToolbar" preserved in JSON.
    pub standart_toolbar: bool,
    pub insert_toolbar: bool,
    pub check_for_updates: bool,
    /// Whole-window UI scale in percent (100 = native). Accessibility
    /// addition with no specified counterpart: the fixed 11 px text and
    /// absolute-pixel dialog layouts cannot grow text alone without
    /// clipping, so the UI scales the entire window (layout stays in
    /// logical pixels, nothing overflows). Applied at startup; a
    /// `SLINT_SCALE_FACTOR` already in the environment wins.
    pub ui_scale_percent: i32,

    // ---- window geometry (-1 = unset) ----
    // C# keeps these in the registry (`WindowTop`/`WindowLeft`/
    // `WindowWidth`/`WindowHeight`, `StartMaximized`); this implementation persists
    // them in the JSON store like every other setting. `-1` means "never
    // saved" and maps to the specified `GetValue` defaults computed against the
    // primary screen at apply time.
    pub window_top: i32,
    pub window_left: i32,
    pub window_width: i32,
    pub window_height: i32,
}

impl Default for Settings {
    /// Mirrors the specified static-constructor defaults.
    fn default() -> Self {
        Self {
            number_of_playbacks: 1,
            playback_speed: 5,
            pause_on_mouse: false,
            block_input_on_playback: false,
            dont_restore_mouse_position_after_playback: false,
            hide_play_wnd: false,
            playback_ignore_timeouts: false,
            enable_keyboard_recording: true,
            enable_mouse_recording: true,
            record_mouse_moves: true,
            record_mouse_offsets: false,
            record_relative_mouse_coords: false,
            invert_mouse_buttons: false,
            hide_recording_confirmation: false,
            abort_play_key: 0x51, // Q
            pause_play_key: 0x50, // P
            record_key: 0x52,     // R
            abort_play_key_mod: HotkeyModifiers::CONTROL,
            pause_play_key_mod: HotkeyModifiers::CONTROL,
            record_key_mod: HotkeyModifiers::CONTROL,
            step_by_step_play_key_mod: HotkeyModifiers::CONTROL | HotkeyModifiers::ALT,
            step_by_step_play_key: 0x79, // F10
            abort_rec_key: 0x51,         // Q
            abort_rec_key_mod: HotkeyModifiers::CONTROL,
            auto_close_shell_open: false,
            play_rec_forms_on_the_right: false,
            start_maximized: false,
            disable_startup_screen: false,
            spy_mode: false,
            auto_play_shell_open: false,
            standart_toolbar: true,
            insert_toolbar: true,
            check_for_updates: true,
            ui_scale_percent: 100,
            window_top: -1,
            window_left: -1,
            window_width: -1,
            window_height: -1,
        }
    }
}

impl Settings {
    /// Specified: `PlaybackIgnoreTimeouts ? 0 : 1.3^(PlaybackSpeed-5)`.
    /// Only DELAY commands consume this.
    /// Effective whole-window scale factor for `ui_scale_percent`,
    /// clamped to 50%..=300% so a hand-edited store cannot produce an
    /// unusable (or negative/zero) window. Exactly 1.0 at the default.
    pub fn ui_scale_factor(&self) -> f32 {
        self.ui_scale_percent.clamp(50, 300) as f32 / 100.0
    }

    pub fn speed_coefficient(&self) -> f64 {
        if self.playback_ignore_timeouts {
            0.0
        } else {
            // Clamp to the documented 0..=9 range here as well as on
            // load (`sanitize_loaded_settings`), mirroring
            // `ui_scale_factor`: a `Settings` built programmatically
            // (or by a future ingress that forgets to sanitize) must
            // not yield an astronomical/infinite coefficient that
            // wedges every DELAY, nor a near-zero one that silently
            // behaves like `playback_ignore_timeouts`. In-range
            // values are untouched.
            1.3f64.powf(self.playback_speed.clamp(0, 9) as f64 - 5.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_coefficient_matches_original() {
        let s = Settings::default();
        assert_eq!(s.speed_coefficient(), 1.0);
        let fast = Settings {
            playback_speed: 9,
            ..Default::default()
        };
        assert!((fast.speed_coefficient() - 1.3f64.powi(4)).abs() < 1e-9);
        let ignored = Settings {
            playback_ignore_timeouts: true,
            ..Default::default()
        };
        assert_eq!(ignored.speed_coefficient(), 0.0);
    }

    #[test]
    fn speed_coefficient_clamps_out_of_range_speed() {
        // Every load path sanitizes to 0..=9, but the accessor must
        // not trust that: an extreme stored/programmatic value used
        // to produce inf (every DELAY wedged ~24 days) or ~0 (delays
        // silently ignored). Out-of-range speeds behave as the
        // nearest in-range speed; the coefficient stays finite.
        for (speed, clamped) in [
            (i32::MAX, 9),
            (1000, 9),
            (10, 9),
            (-1, 0),
            (-1000, 0),
            (i32::MIN, 0),
        ] {
            let s = Settings {
                playback_speed: speed,
                ..Default::default()
            };
            let expected = Settings {
                playback_speed: clamped,
                ..Default::default()
            }
            .speed_coefficient();
            assert_eq!(s.speed_coefficient(), expected, "speed {speed}");
            assert!(s.speed_coefficient().is_finite(), "speed {speed}");
        }
        // Bounds of the in-range coefficient: slowest 1.3^4, fastest
        // 1.3^-5 — never 0 unless timeouts are ignored.
        let slowest = Settings {
            playback_speed: 9,
            ..Default::default()
        };
        let fastest = Settings {
            playback_speed: 0,
            ..Default::default()
        };
        assert!((slowest.speed_coefficient() - 2.8561).abs() < 1e-9);
        assert!((fastest.speed_coefficient() - 1.3f64.powi(-5)).abs() < 1e-12);
        assert!(fastest.speed_coefficient() > 0.0);
    }

    #[test]
    fn ui_scale_factor_defaults_to_one_and_clamps() {
        assert_eq!(Settings::default().ui_scale_factor(), 1.0);
        for (percent, factor) in [
            (150, 1.5),
            (50, 0.5),
            (300, 3.0),
            (0, 0.5),
            (-20, 0.5),
            (10_000, 3.0),
        ] {
            let s = Settings {
                ui_scale_percent: percent,
                ..Default::default()
            };
            assert_eq!(s.ui_scale_factor(), factor, "percent {percent}");
        }
        // Stores written before the field existed load at 100%.
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.ui_scale_percent, 100);
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(json.contains("\"UiScalePercent\":100"));
    }

    #[test]
    fn serde_uses_pascal_case_and_mods_as_int() {
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(json.contains("\"PlaybackSpeed\":5"));
        assert!(json.contains("\"StandartToolbar\":true"));
        assert!(json.contains("\"AbortPlayKeyMod\":2"));
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.abort_play_key, 0x51);
        assert_eq!(
            back.step_by_step_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::ALT
        );
    }
}
