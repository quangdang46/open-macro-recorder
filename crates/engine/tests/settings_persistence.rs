//! Integration tests: `settings_store` file-level persistence — real JSON
//! files in a temp dir exercised through the public `load_*_from` /
//! `save_*_to` / `add_recent_file` API. Complements the unit tests in
//! `settings_store.rs` (which use the same helpers) by asserting the full
//! settings surface round-trips and the documented merge/migration quirks.

use std::fs;
use std::path::PathBuf;

use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store::{
    add_recent_file, load_recent_files_from, load_settings_from, save_recent_files_to,
    save_settings_to, MAX_RECENT_FILES,
};
use openrecorder_engine::HotkeyModifiers;

/// Temp-dir guard: removes the whole per-test directory on drop so the
/// suite doesn't leak `openrecorder-settings-test-*` dirs into $TMPDIR.
struct TempFile {
    dir: PathBuf,
    path: PathBuf,
}

impl std::ops::Deref for TempFile {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.path
    }
}

impl AsRef<std::path::Path> for TempFile {
    fn as_ref(&self) -> &std::path::Path {
        self.path.as_path()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn temp_file(name: &str) -> TempFile {
    // Unique dir per test so parallel tests never share files.
    let dir = std::env::temp_dir().join(format!(
        "openrecorder-settings-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("data.json");
    TempFile { dir, path }
}

fn as_json(s: &Settings) -> serde_json::Value {
    serde_json::to_value(s).unwrap()
}

/// A fully-populated Settings survives save->load with every persisted
/// field identical.
#[test]
fn full_settings_round_trip() {
    let path = temp_file("roundtrip");
    let s = Settings {
        number_of_playbacks: 7,
        playback_speed: 3,
        pause_on_mouse: true,
        block_input_on_playback: true,
        playback_ignore_timeouts: true,
        record_mouse_offsets: true,
        record_relative_mouse_coords: true,
        invert_mouse_buttons: true,
        hide_recording_confirmation: true,
        spy_mode: true,
        standart_toolbar: false,
        abort_play_key: 0x58,
        pause_play_key_mod: HotkeyModifiers::ALT | HotkeyModifiers::SHIFT,
        record_key: 0x46,
        step_by_step_play_key: 0x77,
        ..Default::default()
    };

    save_settings_to(&path, &s).unwrap();
    let loaded = load_settings_from(&path);
    // serde_json::Value equality covers every persisted field at once.
    assert_eq!(as_json(&s), as_json(&loaded));
}

/// Missing and corrupt files both yield defaults — the specified `Load` swallows
/// all I/O and parse errors.
#[test]
fn missing_and_corrupt_files_yield_defaults() {
    let missing = temp_file("missing");
    // temp_file creates the dir but not the file.
    assert_eq!(
        as_json(&load_settings_from(&missing)),
        as_json(&Settings::default())
    );

    let corrupt = temp_file("corrupt");
    fs::write(&corrupt, b"{ this is not json").unwrap();
    assert_eq!(
        as_json(&load_settings_from(&corrupt)),
        as_json(&Settings::default())
    );

    let garbage = temp_file("garbage");
    fs::write(&garbage, b"\x00\x01\x02binary").unwrap();
    assert_eq!(
        as_json(&load_settings_from(&garbage)),
        as_json(&Settings::default())
    );
}

/// Partial JSON merges onto defaults field-by-field (`#[serde(default)]`
/// on the struct); unknown keys are ignored like the specified reader.
#[test]
fn partial_json_merges_with_defaults() {
    let path = temp_file("partial");
    fs::write(
        &path,
        r#"{
            "PlaybackSpeed": 9,
            "PauseOnMouse": true,
            "AbortPlayKey": 88,
            "AbortPlayKeyMod": 6,
            "SomeUnknownFutureKey": "ignored",
            "WindowTop": 999
        }"#,
    )
    .unwrap();
    let s = load_settings_from(&path);
    assert_eq!(s.playback_speed, 9);
    assert!(s.pause_on_mouse);
    assert_eq!(s.abort_play_key, 88);
    assert_eq!(
        s.abort_play_key_mod,
        HotkeyModifiers::SHIFT | HotkeyModifiers::CONTROL // raw value 6
    );
    // Everything else stays at defaults.
    assert_eq!(
        s.number_of_playbacks,
        Settings::default().number_of_playbacks
    );
    assert_eq!(s.pause_play_key, Settings::default().pause_play_key);
    // Window* keys ARE part of the JSON schema — C# persists them in the
    // same registry key as every other setting.
    assert_eq!(s.window_top, 999);
}

/// `{}` deserializes to pure defaults.
#[test]
fn empty_object_yields_defaults() {
    let path = temp_file("empty");
    fs::write(&path, b"{}").unwrap();
    assert_eq!(
        as_json(&load_settings_from(&path)),
        as_json(&Settings::default())
    );
}

/// The `PausePlayKey == 19 -> P + Ctrl` migration runs on every JSON load
/// (it was a registry-path quirk in C#; JSON is the only store here).
#[test]
fn pause_play_key_19_migration_on_load() {
    let path = temp_file("migration");
    fs::write(&path, br#"{"PausePlayKey":19,"PausePlayKeyMod":0}"#).unwrap();
    let s = load_settings_from(&path);
    assert_eq!(s.pause_play_key, 0x50); // P
    assert_eq!(s.pause_play_key_mod, HotkeyModifiers::CONTROL);
    // Non-19 values pass through untouched.
    fs::write(&path, br#"{"PausePlayKey":80,"PausePlayKeyMod":0}"#).unwrap();
    let s = load_settings_from(&path);
    assert_eq!(s.pause_play_key, 80);
    assert_eq!(s.pause_play_key_mod, HotkeyModifiers::NONE);
}

/// Window geometry round-trips through JSON — `Settings.WindowTop`/
/// `Left`/`Width`/`Height` live in the same registry key as the rest of
/// `Settings`, so the single JSON store keeps them too.
#[test]
fn window_geometry_persisted() {
    let path = temp_file("geometry");
    let s = Settings {
        window_top: 111,
        window_left: 222,
        window_width: 333,
        window_height: 444,
        ..Default::default()
    };
    save_settings_to(&path, &s).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    for key in ["WindowTop", "WindowLeft", "WindowWidth", "WindowHeight"] {
        assert!(text.contains(key), "{key} missing from JSON: {text}");
    }
    let loaded = load_settings_from(&path);
    assert_eq!(loaded.window_top, 111);
    assert_eq!(loaded.window_left, 222);
    assert_eq!(loaded.window_width, 333);
    assert_eq!(loaded.window_height, 444);
}

/// Recent files: JSON round-trip, over-cap truncation to
/// `MAX_RECENT_FILES`, and the `add_recent_file` swap-to-front quirk
/// (NOT a true MRU — present entries swap slots 0 and idx).
#[test]
fn recent_files_round_trip_and_quirks() {
    let path = temp_file("recent");
    assert!(load_recent_files_from(&path).is_empty());

    let files: Vec<std::path::PathBuf> = (0..MAX_RECENT_FILES + 2)
        .map(|i| std::path::PathBuf::from(format!("/tmp/m{i}.mcr")))
        .collect();
    save_recent_files_to(&path, &files).unwrap();
    let loaded = load_recent_files_from(&path);
    assert_eq!(loaded.len(), MAX_RECENT_FILES);
    assert_eq!(loaded[0].as_path(), std::path::Path::new("/tmp/m0.mcr"));

    // Swap quirk at the file level: load, record an existing mid-list
    // entry, save, reload.
    let mut files = load_recent_files_from(&path);
    add_recent_file(&mut files, std::path::Path::new("/tmp/m2.mcr")); // was at index 2 -> swaps with index 0
    save_recent_files_to(&path, &files).unwrap();
    let reloaded = load_recent_files_from(&path);
    assert_eq!(reloaded[0].as_path(), std::path::Path::new("/tmp/m2.mcr"));
    assert_eq!(reloaded[2].as_path(), std::path::Path::new("/tmp/m0.mcr")); // swapped, not moved

    // New path on a full list drops the last entry and inserts at 0.
    let mut files = load_recent_files_from(&path);
    add_recent_file(&mut files, std::path::Path::new("/tmp/new.mcr"));
    save_recent_files_to(&path, &files).unwrap();
    let reloaded = load_recent_files_from(&path);
    assert_eq!(reloaded[0].as_path(), std::path::Path::new("/tmp/new.mcr"));
    assert_eq!(reloaded.len(), MAX_RECENT_FILES);
    assert!(!reloaded.contains(&std::path::PathBuf::from("/tmp/m4.mcr")));

    // Corrupt recent file -> empty list.
    fs::write(&path, b"not json").unwrap();
    assert!(load_recent_files_from(&path).is_empty());
}

/// `serde` field names are PascalCase matching the specified `SettingsData`
/// JSON store, including the preserved `StandartToolbar` typo.
#[test]
fn json_field_names_match_csharp_settingsdata() {
    let path = temp_file("names");
    save_settings_to(&path, &Settings::default()).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    for key in [
        "\"NumberOfPlaybacks\"",
        "\"PlaybackSpeed\"",
        "\"PauseOnMouse\"",
        "\"BlockInputOnPlayback\"",
        "\"PlaybackIgnoreTimeouts\"",
        "\"EnableKeyboardRecording\"",
        "\"RecordMouseOffsets\"",
        "\"RecordRelativeMouseCoords\"",
        "\"InvertMouseButtons\"",
        "\"HideRecordingConfirmation\"",
        "\"AbortPlayKey\"",
        "\"AbortPlayKeyMod\"",
        "\"PausePlayKeyMod\"",
        "\"RecordKeyMod\"",
        "\"StepByStepPlayKeyMod\"",
        "\"StepByStepPlayKey\"",
        "\"AbortRecKey\"",
        "\"AbortRecKeyMod\"",
        "\"StandartToolbar\"",
        "\"InsertToolbar\"",
        "\"CheckForUpdates\"",
        "\"SpyMode\"",
        "\"AutoPlayShellOpen\"",
    ] {
        assert!(text.contains(key), "missing {key} in {text}");
    }
}
