//! Edge-case tests for the `settings.json` store (`settings_store`),
//! complementary to `settings_persistence.rs`: malformed files, `null`
//! values, wrong JSON types per field, unknown-key handling, and the
//! documented C# default table. Every assertion reflects verified actual
//! behavior of `load_settings_from` / `save_settings_to`.
//!
//! Load semantics under test (`settings_store.rs`):
//! - missing/unreadable file -> `Settings::default()`;
//! - non-object or unparseable document -> `Settings::default()` for the
//!   WHOLE file;
//! - a wrong-typed FIELD falls back to THAT field's default while the
//!   other fields still load (per-field tolerant parse — each value is
//!   read independently; one bad value must not reset every setting),
//!   except that an unambiguous alternative spelling of the same value
//!   (a decimal string for an integer field, `"true"`/`1` for a boolean
//!   field) loads as the value it denotes;
//! - unknown keys are ignored on load; on save they are PRESERVED in the
//!   document (W4-H1 per-key merge — `SetValue` never deletes sibling
//!   registry values), while changed settings keys are overlaid.

use std::fs;
use std::path::PathBuf;

use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store::{load_settings_from, save_settings_to};
use openrecorder_engine::HotkeyModifiers;

fn temp_file(name: &str) -> PathBuf {
    // Unique dir per test so parallel tests never share files.
    let dir = std::env::temp_dir().join(format!(
        "openrecorder-settings-edge-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("settings.json")
}

fn as_json(s: &Settings) -> serde_json::Value {
    serde_json::to_value(s).unwrap()
}

/// 1) A missing file yields the full default table.
#[test]
fn missing_file_yields_defaults() {
    let path = temp_file("missing");
    // temp_file creates the dir but never writes settings.json.
    assert_eq!(
        as_json(&load_settings_from(&path)),
        as_json(&Settings::default())
    );
}

/// 2) Corrupt JSON — malformed text, binary garbage, and valid JSON whose
/// top level is not an object — all yield defaults (infallible load).
#[test]
fn corrupt_json_yields_defaults() {
    for (name, bytes) in [
        ("malformed", b"{ not json !!!".as_slice()),
        ("binary", b"\x00\x01\x02\xff\xfe".as_slice()),
        ("array", b"[1,2,3]".as_slice()),
        ("string", b"\"just a string\"".as_slice()),
        ("null", b"null".as_slice()),
        ("number", b"42".as_slice()),
    ] {
        let path = temp_file(name);
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            as_json(&load_settings_from(&path)),
            as_json(&Settings::default()),
            "case {name}"
        );
    }
}

/// 3) `"PlaybackSpeed": null` is a type error for `i32`, so ONLY that
/// field falls back to its default (W4-M8 per-field tolerant parse —
/// the specified `GetValue` analogue reads each value independently). The
/// valid fields elsewhere in the same file survive. No panic.
#[test]
fn null_playback_speed_falls_back_per_field() {
    let path = temp_file("null-speed");
    fs::write(
        &path,
        br#"{"PlaybackSpeed":null,"NumberOfPlaybacks":42,"PauseOnMouse":true}"#,
    )
    .unwrap();
    let s = load_settings_from(&path);
    assert_eq!(s.playback_speed, Settings::default().playback_speed);
    assert_eq!(s.number_of_playbacks, 42);
    assert!(s.pause_on_mouse);
}

/// 4) Wrong types per field are tolerated PER FIELD: an ambiguous bad
/// field falls back to its default while the sentinel valid fields
/// (`NumberOfPlaybacks:42`, `PlaybackSpeed:9`) still load. Covers
/// int<-string, bool<-string, bool<-null, int<-bool, and mod<-string.
/// (Unambiguous alternative spellings are NOT in the fallback list: a
/// numeric 0/1 or `"true"` spelling coerces to the boolean it denotes,
/// like the launcher store — `SpyMode:1` and `PauseOnMouse:"true"`
/// below load as true, not the false default — and a decimal string
/// coerces to the integer it denotes, so `WindowTop:"100"` loads as
/// 100, and a word-bool spelling such as `"yes"` loads as the boolean
/// it denotes. Only ambiguous spellings such as `"100px"` fall back.)
#[test]
fn wrong_field_types_fall_back_per_field() {
    for (name, key, value) in [
        ("int-from-string", "PlaybackSpeed", r#""fast""#),
        ("int-from-float", "NumberOfPlaybacks", "2.5"),
        ("bool-from-string", "PauseOnMouse", r#""true""#),
        ("bool-from-word-string", "PauseOnMouse", r#""yes""#),
        ("bool-from-int", "SpyMode", "1"),
        ("bool-from-null", "HidePlayWnd", "null"),
        ("mod-from-string", "AbortPlayKeyMod", r#""ctrl""#),
        ("mod-from-bool", "RecordKeyMod", "true"),
        ("window-from-string", "WindowTop", r#""100""#),
        ("window-from-ambiguous-string", "WindowTop", r#""100px""#),
    ] {
        let path = temp_file(name);
        // Sentinel valid fields prove the good values survive; the bad
        // key replaces its own sentinel slot so no duplicate keys are
        // emitted (serde_json rejects/last-wins duplicates — either way
        // the per-field probe sees only the bad value).
        let sentinels = match key {
            "PlaybackSpeed" => r#""NumberOfPlaybacks":42"#.to_string(),
            "NumberOfPlaybacks" => r#""PlaybackSpeed":9"#.to_string(),
            _ => r#""NumberOfPlaybacks":42,"PlaybackSpeed":9"#.to_string(),
        };
        fs::write(&path, format!(r#"{{{sentinels},"{key}":{value}}}"#)).unwrap();
        let s = load_settings_from(&path);
        // The sentinel fields survive UNLESS the bad key IS one of them.
        if key != "PlaybackSpeed" {
            assert_eq!(s.playback_speed, 9, "case {name}");
        } else {
            assert_eq!(s.playback_speed, Settings::default().playback_speed);
        }
        if key != "NumberOfPlaybacks" {
            assert_eq!(s.number_of_playbacks, 42, "case {name}");
        } else {
            assert_eq!(
                s.number_of_playbacks,
                Settings::default().number_of_playbacks,
                "case {name}"
            );
        }
        // The bad field itself lands on its default, unless its
        // spelling unambiguously denotes a value, which then loads.
        let d = Settings::default();
        match (name, key) {
            (_, "PlaybackSpeed") => assert_eq!(s.playback_speed, d.playback_speed, "case {name}"),
            (_, "NumberOfPlaybacks") => {
                assert_eq!(s.number_of_playbacks, d.number_of_playbacks, "case {name}")
            }
            // String bool spellings coerce ("true"/"yes" -> true).
            ("bool-from-string" | "bool-from-word-string", _) => {
                assert!(s.pause_on_mouse, "case {name}")
            }
            (_, "PauseOnMouse") => assert!(!s.pause_on_mouse, "case {name}"),
            // Numeric bool spelling coerces (1 -> true).
            (_, "SpyMode") => assert!(s.spy_mode, "case {name}"),
            (_, "HidePlayWnd") => assert!(!s.hide_play_wnd, "case {name}"),
            (_, "AbortPlayKeyMod") => {
                assert_eq!(s.abort_play_key_mod, d.abort_play_key_mod, "case {name}")
            }
            (_, "RecordKeyMod") => assert_eq!(s.record_key_mod, d.record_key_mod, "case {name}"),
            // Decimal-string spelling coerces ("100" -> 100); the
            // ambiguous "100px" keeps the default.
            ("window-from-string", _) => assert_eq!(s.window_top, 100, "case {name}"),
            (_, "WindowTop") => assert_eq!(s.window_top, d.window_top, "case {name}"),
            _ => unreachable!("unlisted key {key}"),
        }
    }
}

/// 4b) Conversely, missing fields merge onto defaults one-by-one — only
/// present-and-well-typed keys override (`#[serde(default)]`).
#[test]
fn absent_fields_merge_onto_defaults() {
    let path = temp_file("absent");
    fs::write(&path, br#"{"PlaybackSpeed":9}"#).unwrap();
    let s = load_settings_from(&path);
    assert_eq!(s.playback_speed, 9);
    assert_eq!(s.number_of_playbacks, 1); // absent -> default
    assert_eq!(s.pause_play_key, 0x50);
}

/// 5) Unknown keys are ignored on load and PRESERVED on save (W4-H1
/// per-key merge): the specified registry keeps sibling values (`Email`/`Code`,
/// `Hotkey{n}*`, `RecentFile{n}`) in the same key and per-value
/// `SetValue` never deletes them — the JSON merge now matches by keeping
/// any key this process didn't change. Changed settings keys are still
/// overlaid from the in-memory `Settings`.
#[test]
fn unknown_keys_preserved_on_save() {
    let path = temp_file("unknown");
    fs::write(
        &path,
        r#"{"PlaybackSpeed":9,"NumberOfPlaybacks":42,"FutureKey":"ignored","Another":123}"#,
    )
    .unwrap();
    let s = load_settings_from(&path);
    assert_eq!(s.playback_speed, 9);
    assert_eq!(s.number_of_playbacks, 42);

    save_settings_to(&path, &s).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    // Unchanged save -> foreign keys survive verbatim.
    assert!(text.contains("FutureKey"), "{text}");
    assert!(text.contains("Another"), "{text}");
    // And the surviving values round-trip.
    let reloaded = load_settings_from(&path);
    assert_eq!(reloaded.playback_speed, 9);
    assert_eq!(reloaded.number_of_playbacks, 42);
}

/// 5b) A CHANGED settings key is still overlaid while unknown keys stay.
#[test]
fn changed_key_overlaid_unknown_keys_kept() {
    let path = temp_file("unknown-changed");
    fs::write(&path, r#"{"PlaybackSpeed":9,"FutureKey":"keep"}"#).unwrap();
    let mut s = load_settings_from(&path);
    s.playback_speed = 3;
    save_settings_to(&path, &s).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("FutureKey"), "{text}");
    assert!(text.contains("\"PlaybackSpeed\":3"), "{text}");
}

/// 6) Spot-check the documented C# defaults: playback_speed=5,
/// number_of_playbacks=1, hotkey modifier flags Alt=1 Ctrl=2 Shift=4
/// Win=8 — plus the full default table for completeness.
#[test]
fn defaults_match_documented_csharp_values() {
    let s = Settings::default();

    assert_eq!(s.playback_speed, 5);
    assert_eq!(s.number_of_playbacks, 1);

    assert_eq!(HotkeyModifiers::ALT.0, 1);
    assert_eq!(HotkeyModifiers::CONTROL.0, 2);
    assert_eq!(HotkeyModifiers::SHIFT.0, 4);
    assert_eq!(HotkeyModifiers::WIN.0, 8);
    assert_eq!(HotkeyModifiers::NONE.0, 0);

    // Full 37-field table (settings.rs `Default` impl).
    assert!(!s.pause_on_mouse);
    assert!(!s.block_input_on_playback);
    assert!(!s.dont_restore_mouse_position_after_playback);
    assert!(!s.hide_play_wnd);
    assert!(!s.playback_ignore_timeouts);
    assert!(s.enable_keyboard_recording);
    assert!(s.enable_mouse_recording);
    assert!(s.record_mouse_moves);
    assert!(!s.record_mouse_offsets);
    assert!(!s.record_relative_mouse_coords);
    assert!(!s.invert_mouse_buttons);
    assert!(!s.hide_recording_confirmation);
    assert_eq!(s.abort_play_key, 0x51); // Q
    assert_eq!(s.pause_play_key, 0x50); // P
    assert_eq!(s.record_key, 0x52); // R
    assert_eq!(s.abort_play_key_mod, HotkeyModifiers::CONTROL);
    assert_eq!(s.pause_play_key_mod, HotkeyModifiers::CONTROL);
    assert_eq!(s.record_key_mod, HotkeyModifiers::CONTROL);
    assert_eq!(
        s.step_by_step_play_key_mod,
        HotkeyModifiers::CONTROL | HotkeyModifiers::ALT // Ctrl+Alt = 3
    );
    assert_eq!(s.step_by_step_play_key, 0x79); // F10
    assert_eq!(s.abort_rec_key, 0x51); // Q
    assert_eq!(s.abort_rec_key_mod, HotkeyModifiers::CONTROL);
    assert!(!s.auto_close_shell_open);
    assert!(!s.play_rec_forms_on_the_right);
    assert!(!s.start_maximized);
    assert!(!s.disable_startup_screen);
    assert!(!s.spy_mode);
    assert!(!s.auto_play_shell_open);
    assert!(s.standart_toolbar); // preserved "StandartToolbar" spelling
    assert!(s.insert_toolbar);
    assert!(s.check_for_updates);
    assert_eq!(s.window_top, -1);
    assert_eq!(s.window_left, -1);
    assert_eq!(s.window_width, -1);
    assert_eq!(s.window_height, -1);
}

/// 7) save -> load round-trips EVERY field. All values chosen distinct
/// from defaults; `pause_play_key` avoids 19 so the load-time migration
/// does not fire.
#[test]
fn save_load_round_trip_preserves_every_field() {
    let path = temp_file("roundtrip-all");
    let s = Settings {
        number_of_playbacks: 0, // infinite
        playback_speed: 0,
        pause_on_mouse: true,
        block_input_on_playback: true,
        dont_restore_mouse_position_after_playback: true,
        hide_play_wnd: true,
        playback_ignore_timeouts: true,
        enable_keyboard_recording: false,
        enable_mouse_recording: false,
        record_mouse_moves: false,
        record_mouse_offsets: true,
        record_relative_mouse_coords: true,
        invert_mouse_buttons: true,
        hide_recording_confirmation: true,
        abort_play_key: 0x41,
        pause_play_key: 0x42, // != 19, no migration
        record_key: 0x43,
        abort_play_key_mod: HotkeyModifiers::ALT,
        pause_play_key_mod: HotkeyModifiers::WIN,
        record_key_mod: HotkeyModifiers::SHIFT | HotkeyModifiers::CONTROL,
        step_by_step_play_key_mod: HotkeyModifiers::NONE,
        step_by_step_play_key: 0x11,
        abort_rec_key: 0x12,
        abort_rec_key_mod: HotkeyModifiers::ALT | HotkeyModifiers::SHIFT | HotkeyModifiers::WIN,
        auto_close_shell_open: true,
        play_rec_forms_on_the_right: true,
        start_maximized: true,
        disable_startup_screen: true,
        spy_mode: true,
        auto_play_shell_open: true,
        standart_toolbar: false,
        insert_toolbar: false,
        check_for_updates: false,
        window_top: 10,
        window_left: 20,
        window_width: 800,
        window_height: 600,
        ui_scale_percent: 150,
    };

    save_settings_to(&path, &s).unwrap();
    let loaded = load_settings_from(&path);
    // serde_json::Value equality covers all 38 persisted fields at once.
    assert_eq!(as_json(&s), as_json(&loaded));
}
