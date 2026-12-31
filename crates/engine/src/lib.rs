pub mod backends;
pub mod balancing_regex;
pub mod clipboard;
pub mod collection;
pub mod command;
pub mod command_parsers;
pub mod commands;
pub mod commands_if;
pub mod commands_wait;
pub mod csharp_runner;
pub mod display_text;
pub mod dotnet_regex;
pub mod host;
pub mod interrupt;
pub mod license;
pub(crate) mod macro_path;
pub mod mcr;
pub mod mcr_write;
pub mod playback;
pub mod primitives;
pub mod recording;
pub mod screen_match;
pub mod settings;
pub mod settings_store;
pub mod single_instance;
pub mod stdio;
mod unicode_blocks;

#[cfg(target_os = "linux")]
pub use backends::{
    classify_linux_session, linux_session, linux_session_diagnostic, LinuxHost, LinuxInputRecorder,
    LinuxRecordedEvent, LinuxSession, PortalCaptureState, PortalCaptureStatus,
};
pub use backends::{create_host, HeadlessHost, MockHost, RecordedCall};
#[cfg(target_os = "macos")]
pub use backends::{
    MacInputRecorder, MacosHost, RecordedInputEvent, RecordedMouseButton,
};
pub use clipboard::{
    clipboard_matches, clipboard_text, empty_clipboard, increment_clipboard, paste,
    rearm_clipboard_warnings_after_read, restore, set_clipboard_value, snapshot_all,
    type_text_via_clipboard, ClipboardSnapshot,
    MAX_CLIPBOARD_SNAPSHOT_BYTES,
};
pub use collection::{
    duplicate_label_warning_text, FileMacroParser, MacroCommandsCollection, MacroFileParser,
    DUP_LABEL_WARNING,
};
pub use command::{
    escape_text, escape_text_last_field, hotkey_string, is_integer, is_numeric, like,
    parse_integer, parse_integer_saturating, parse_numeric, parse_unsigned_integer,
    parse_updown_decimal, parse_updown_int, parse_updown_int_zero_is_value, pause_execution,
    raw_last_field, unescape_text,
    CommandContext, CommandKind, ItemColor, MacroCommand, RepeatState, SharedCommand,
    StructureIndex,
};
pub use host::{
    ClipboardFormatsSnapshot, ClipboardTextRead, InputWatch, PlatformHost, PlaybackHost,
    ScreenCapture, ScreenCaptureRgb24,
};
pub use license::{
    serial_expiration_date, trial_days_left, verify_credentials, VerifyResult,
    MAX_CREDENTIAL_CHARS, PUBLIC_KEY_XML,
};
pub use macro_path::{
    open_file_launch_error, open_url_control_char_error, unquote_pasted_path,
    windows_mangled_write_path,
};
pub use mcr_write::{
    apply_compiled_exe_trailer, compiled_exe_trailer_line, extract_compiled_exe_trailer,
    parse_compiled_exe_trailer, serialize_commands, serialize_commands_with_delay_prefixes,
    serialize_with_trailer, write_commands_to_file, CompiledExeSettings,
};
pub use playback::{PlaybackEngine, PlaybackEvent};
pub use primitives::{
    canonical_hotkey_vk, effective_hotkey_chord, hotkey_chords_collide, is_armable_hotkey_vk,
    is_unbound_key_name, key_name_by_vk, keycode_escape_tail, keys_representation, vk_by_key_name,
    ClipboardCompareType, CoordinatesMode, HotkeyModifiers, KeyboardEventType, MouseEventCodes,
    Rect, ShutdownType,
};
pub use recording::{
    merge_recorded, remove_last_key_event, remove_last_key_event_for_trigger,
    remove_last_key_event_for_trigger_with_origins, remove_last_mouse_clicks, wheel_delta_units,
    InputRecorder, MergeOutcome, PressOrigin, RecordMergeMode, Recorder, RecordingMouse,
    TriggerChord, WheelScroll, MACOS_SCROLL_UNITS_PER_NOTCH, WINDOWS_WHEEL_DELTA,
};
pub use screen_match::{
    capture_with_cursor_park, capture_with_cursor_park_located, decode_base64_image,
    decode_to_rgb24, find_pixel, get_bitmap_as_base64, get_pixel_color, image_search_region,
    match_center_screen_pos, search_bitmap, set_cursor_to_match, Rgb24Image,
};
pub use settings::Settings;
pub use settings_store::{
    absolute_base_dir, add_and_save_recent_file, add_recent_file, clear_recent_files,
    clear_recent_files_to, config_dir, copy_file_atomic,
    copy_file_attributes_best_effort, ensure_not_mangled_windows_write_path,
    ensure_not_reserved_windows_device_path, license_path, load_license, load_license_from,
    load_recent_files, load_recent_files_from, load_settings, load_settings_from,
    parse_store_value, posix_acl_access_mask, preserve_corrupt_store, preserve_store_backup,
    read_store_text, recent_path, record_recent_file, resolve_symlink_target,
    resolved_landing_path, save_license,
    save_license_to, save_recent_files, save_recent_files_to, save_settings, save_settings_to,
    settings_path, short_staging_base_for, sweep_orphan_tmp_files, sweep_orphan_tmp_files_for,
    windows_mangled_write_path_reason, windows_reserved_device_component,
    windows_reserved_device_path_reason, write_file_atomic, write_json_atomic, LicenseRecord,
    StoreShape, MAX_RECENT_FILES,
};
pub use single_instance::{
    forward_to_instance, send_request, AcquireError, InstanceKind, InstanceServer, ShowMeRequest,
    SingleInstanceGuard, LAUNCHER_MUTEX_NAME, RECORDER_MUTEX_NAME,
};

/// Register every command module's `.mcr` parser with the `mcr` registry —
/// call once before `mcr::parse_commands`/`parse_multiline` (each module's
/// `register_*_parser` is idempotent).
pub fn register_command_parsers() {
    command_parsers::register_all();
}

#[cfg(test)]
mod stdio_panic_guard {
    /// `println!`/`eprintln!`/`print!`/`eprint!` panic when the write
    /// fails — broken pipe, full disk, closed log pipe under cron.
    /// Every informational line in this crate goes through the lossy
    /// `out_line!`/`err_line!` in `stdio` instead; this guard keeps a
    /// future diagnostic from reintroducing the panic (the ui crate
    /// has the same guard). `build.rs` is exempt by construction:
    /// only `src/` is scanned, and cargo directives need `println!`.
    #[test]
    fn no_panicking_stdio_macros_in_engine_sources() {
        // Tokens built with concat! so this guard does not flag itself.
        let macros = [
            concat!("print", "ln!("),
            concat!("eprint", "ln!("),
            concat!("print", "!("),
            concat!("eprint", "!("),
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src];
        let mut offenders = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        let trimmed = line.trim_start();
                        if trimmed.starts_with("//") {
                            continue;
                        }
                        for m in macros {
                            let mut from = 0;
                            while let Some(at) = line[from..].find(m) {
                                let at = from + at;
                                // Word boundary: `my_println!(` or a
                                // path-qualified lookalike is not the
                                // std macro.
                                let before_ok = at == 0
                                    || !matches!(
                                        line.as_bytes()[at - 1],
                                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':'
                                    );
                                if before_ok {
                                    offenders.push(format!("{}:{}", path.display(), i + 1));
                                }
                                from = at + m.len();
                            }
                        }
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "panicking stdio macros remain (use crate::out_line!/err_line!): {offenders:?}"
        );
    }
}
