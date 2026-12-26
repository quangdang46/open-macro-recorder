//! Integration tests for the `TYPE DATE` / `TYPE ENVIRONMENT` commands'
//! date-format semantics — the divergences fixed in
//! `commands/input.rs`:
//!
//! - `TypeEnvirVar` DISAGREES across the reference trees: the
//!   recorder/launcher paste the env var's raw value, while the
//!   compiled-runner template `extp_etl` uses the VALUE as a .NET
//!   date-format string. `compiled_runner` selects which runs — the
//!   tests below exercise the runner path; an unset variable and a
//!   defined-but-empty one both type nothing, never the current
//!   date/time an empty format string would produce.
//! - `DateTime.ToString` resolves a single-character format string (and
//!   the empty string) as a .NET STANDARD format specifier before custom
//!   parsing — e.g. "d" is the short date "M/d/yyyy", "t" is "h:mm tt",
//!   "s" is the sortable ISO pattern.
//!
//! Each `process()` runs the full clipboard dance (~1.7 s of spec-faithful
//! pauses), so the suite stays small and asserts on the clipboard text
//! the command staged for Ctrl+V.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use openrecorder_engine::command::{CommandContext, CommandKind, RepeatState};
use openrecorder_engine::commands::input::{TypeDateCommand, TypeEnvironmentCommand};
use openrecorder_engine::host::{PlatformHost, PlaybackHost};
use openrecorder_engine::primitives::KeyboardEventType;
use openrecorder_engine::settings::Settings;
use openrecorder_engine::MacroCommand;

/// RAII env-var guard: `set` records the prior value and `Drop` restores
/// it (or removes the var), so a failed assert can't leak `set_var`
/// state into the rest of the test binary.
struct EnvVar(&'static str, Option<String>);

impl EnvVar {
    fn set(name: &'static str, value: &str) -> Self {
        let prev = std::env::var(name).ok();
        std::env::set_var(name, value);
        EnvVar(name, prev)
    }

    /// Defensive counterpart to `set`: removes `name` for the guard's
    /// lifetime (restoring any prior value on drop) so the test doesn't
    /// depend on the var being absent from the ambient environment.
    fn unset(name: &'static str) -> Self {
        let prev = std::env::var(name).ok();
        std::env::remove_var(name);
        EnvVar(name, prev)
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => std::env::set_var(self.0, v),
            None => std::env::remove_var(self.0),
        }
    }
}

/// Clipboard-only host: records the last text staged via
/// `clipboard_set_text` (the value `set_clipboard_value` verified before
/// the Ctrl+V). Everything else is a no-op default.
struct ClipHost {
    clipboard: Mutex<Option<String>>,
}

impl PlatformHost for ClipHost {
    fn clipboard_get_text(&self) -> Option<String> {
        self.clipboard.lock().unwrap().clone()
    }
    fn clipboard_set_text(&self, text: &str) {
        *self.clipboard.lock().unwrap() = Some(text.to_string());
    }
    fn clipboard_clear(&self) {
        *self.clipboard.lock().unwrap() = None;
    }
    fn send_key(&self, _vk: i32, _event: KeyboardEventType) {}
}

struct NullPlayback {
    stopped: AtomicBool,
}

impl PlaybackHost for NullPlayback {
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
    fn pause_playback(&mut self) {}
    fn resume_playback(&mut self) {}
    fn stop_playback(&mut self) {}
    fn pause_play_wait_for_user(&mut self) {}
    fn resume_play_wait_for_user(&mut self) {}
}

/// Run `cmd.process()` once and return the clipboard text it staged.
/// `type_text_via_clipboard` restores the snapshot at the end, so start
/// from an empty clipboard — the staged text is then what remains.
fn typed_text(cmd: &mut dyn MacroCommand) -> Option<String> {
    typed_text_in_mode(cmd, false)
}

/// Same as `typed_text` but with the compiled-runner context flag —
/// `extp_etl` `TYPE ENVIRONMENT` semantics.
fn typed_text_runner(cmd: &mut dyn MacroCommand) -> Option<String> {
    typed_text_in_mode(cmd, true)
}

fn typed_text_in_mode(cmd: &mut dyn MacroCommand, compiled_runner: bool) -> Option<String> {
    let host = ClipHost {
        clipboard: Mutex::new(None),
    };
    let mut playback = NullPlayback {
        stopped: AtomicBool::new(false),
    };
    let settings = Settings::default();
    let labels = HashMap::new();
    let mut repeaters: Vec<RepeatState> = Vec::new();
    let commands: Vec<openrecorder_engine::command::SharedCommand> = Vec::new();
    let mut cx = CommandContext {
        index: 0,
        commands: &commands,
        label_commands: &labels,
        repeaters: &mut repeaters,
        host: &host,
        playback: &mut playback,
        settings: &settings,
        own_kind: CommandKind::Other,
        own_mouse_event_code: None,
        compiled_runner,
        structure: None,
    };
    cmd.process(&mut cx);
    let text = host.clipboard.lock().unwrap().clone();
    text
}

fn is_hhmm(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b':'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
}

#[test]
fn type_environment_env_value_is_a_date_format() {
    // COMPILED-RUNNER mode: env var holds a .NET date-format string,
    // not literal text (extp_etl `TypeEnvirVar`).
    let _format = EnvVar::set("OPENREC_ITEST_FORMAT", "HH:mm");
    let mut cmd = TypeEnvironmentCommand {
        var_name: "OPENREC_ITEST_FORMAT".to_string(),
    };
    let text = typed_text_runner(&mut cmd).expect("clipboard text");
    assert!(is_hhmm(&text), "typed {text:?} is not HH:mm");
}

#[test]
fn type_environment_app_mode_pastes_raw_value() {
    // Recorder/launcher `TypeEnvirVar` types the variable's raw
    // contents — even when the value looks like a date format.
    let _raw = EnvVar::set("OPENREC_ITEST_RAW", "HH:mm");
    let mut cmd = TypeEnvironmentCommand {
        var_name: "OPENREC_ITEST_RAW".to_string(),
    };
    let text = typed_text(&mut cmd).expect("clipboard text");
    assert_eq!(text, "HH:mm");
}

#[test]
fn type_environment_unset_and_empty_vars_type_nothing() {
    // An unset var types the empty string in both modes — feeding
    // "" to the runner's date formatter would type the current
    // date/time, which an absent variable does not ask for. A
    // defined-but-empty var is the same empty payload.
    // `unset` (not just "hope it's absent"): a leaked
    // OPENREC_ITEST_DEFINITELY_MISSING in the environment would flip
    // the runner branch to date-format parsing of its value.
    let _missing = EnvVar::unset("OPENREC_ITEST_DEFINITELY_MISSING");
    let mut cmd = TypeEnvironmentCommand {
        var_name: "OPENREC_ITEST_DEFINITELY_MISSING".to_string(),
    };
    let text = typed_text_runner(&mut cmd);
    assert!(text.is_none() || text.as_deref() == Some(""), "{text:?}");

    let mut cmd = TypeEnvironmentCommand {
        var_name: "OPENREC_ITEST_DEFINITELY_MISSING".to_string(),
    };
    let text = typed_text(&mut cmd);
    assert!(text.is_none() || text.as_deref() == Some(""), "{text:?}");

    let _empty = EnvVar::set("OPENREC_ITEST_EMPTY", "");
    for runner in [true, false] {
        let mut cmd = TypeEnvironmentCommand {
            var_name: "OPENREC_ITEST_EMPTY".to_string(),
        };
        let text = if runner {
            typed_text_runner(&mut cmd)
        } else {
            typed_text(&mut cmd)
        };
        assert!(
            text.is_none() || text.as_deref() == Some(""),
            "runner={runner} {text:?}"
        );
    }
}

#[test]
fn type_environment_invalid_format_panics_like_format_exception() {
    // Runner mode: an invalid format (eight 'f' fraction specifiers;
    // .NET allows at most seven) throws FormatException — surfaced as
    // a Rust panic that playback's catch_unwind turns into the same
    // "execution error" path as TYPE DATE's invalid formats. App mode
    // types the raw value without parsing.
    let _bad = EnvVar::set("OPENREC_ITEST_BAD", "ffffffff");
    let mut cmd = TypeEnvironmentCommand {
        var_name: "OPENREC_ITEST_BAD".to_string(),
    };
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        typed_text_runner(&mut cmd);
    }))
    .is_err());
    let mut cmd = TypeEnvironmentCommand {
        var_name: "OPENREC_ITEST_BAD".to_string(),
    };
    let text = typed_text(&mut cmd).expect("clipboard text");
    assert_eq!(text, "ffffffff");
}

#[test]
fn type_date_single_char_standard_formats() {
    // Each of these is ONE character -> .NET standard format specifier,
    // resolved before custom-specifier parsing.
    let cases: &[(&str, fn(&str) -> bool)] = &[
        // "d" -> "M/d/yyyy" short date: exactly two '/' separators.
        ("d", |s| s.matches('/').count() == 2),
        // "D" -> "dddd, MMMM d, yyyy" long date: two commas, no slashes.
        ("D", |s| s.matches(',').count() == 2 && !s.contains('/')),
        // "t" -> "h:mm tt" short time: one ':' and an AM/PM designator.
        ("t", |s| {
            s.matches(':').count() == 1 && (s.ends_with("AM") || s.ends_with("PM"))
        }),
        // "T" -> "h:mm:ss tt" long time: two ':' and AM/PM.
        ("T", |s| {
            s.matches(':').count() == 2 && (s.ends_with("AM") || s.ends_with("PM"))
        }),
        // "s" -> sortable "yyyy-MM-ddTHH:mm:ss".
        ("s", |s| {
            s.len() == 19
                && s.as_bytes()[4] == b'-'
                && s.as_bytes()[7] == b'-'
                && s.as_bytes()[10] == b'T'
        }),
        // "m" -> "MMMM d" month/day: a month name then the day number.
        ("m", |s| {
            s.split_whitespace().count() == 2
                && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        }),
        // "y" -> "MMMM yyyy" year/month.
        ("y", |s| s.split_whitespace().count() == 2),
        // "r" -> RFC1123 "ddd, dd MMM yyyy HH:mm:ss GMT".
        ("r", |s| s.ends_with(" GMT") && s.contains(',')),
        // "u" -> universal sortable "yyyy-MM-dd HH:mm:ssZ".
        ("u", |s| {
            s.len() == 20 && s.ends_with('Z') && s.as_bytes()[10] == b' '
        }),
    ];
    for (format, check) in cases {
        let mut cmd = TypeDateCommand {
            format_string: (*format).to_string(),
        };
        let text = typed_text(&mut cmd).unwrap_or_else(|| panic!("format {format:?}"));
        assert!(check(&text), "format {format:?} typed {text:?}");
    }
}

#[test]
fn type_date_empty_format_types_nothing() {
    // An empty stored format (a hand-edited `TYPE DATE : ` line)
    // types nothing: the command guards on the empty field instead
    // of feeding "" to the formatter, where it would mean the
    // general date/time pattern. No clipboard text is staged.
    let mut cmd = TypeDateCommand {
        format_string: String::new(),
    };
    assert_eq!(typed_text(&mut cmd), None);
}

#[test]
fn type_date_multi_char_stays_custom() {
    // Two-character strings are custom format specifiers, not standard
    // aliases: "mm" is MINUTES (0-59), while single "m" is month/day.
    let mut cmd = TypeDateCommand {
        format_string: "mm".to_string(),
    };
    let text = typed_text(&mut cmd).expect("clipboard text");
    let minute: u32 = text.parse().expect("mm is a bare minute number");
    assert!(minute <= 59, "{text:?}");

    // And the default format still works.
    let mut cmd = TypeDateCommand::default();
    let text = typed_text(&mut cmd).expect("clipboard text");
    assert_eq!(text.matches('/').count(), 2, "{text:?}");
    assert!(text.contains(':'), "{text:?}");
}
