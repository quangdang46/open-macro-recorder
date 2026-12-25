//! `.mcr` / compiled-EXE **writer** — the `ToString()`-per-line
//! serialization side of `MacroCommand.ReadCommandsFromFile`'s inverse
//! (C# the specification/the specification `foreach (var c in _commands)
//! w.WriteLine(c.ToString())` and the specification `commands[i].ToString()
//! + "\n"`).
//!
//! Every command's line text comes from [`MacroCommand::to_line`]; this
//! module only owns the framing:
//!
//! * [`serialize_commands`] — one `to_line()` + `'\n'` per command. Newline
//!   is always LF: the specified file-save path uses `StreamWriter.WriteLine`
//!   (`Environment.NewLine`), but the fixture corpus is LF-only and the
//!   compiled-EXE writer hardcodes `"\n"`, so LF is
//!   the canonical port output on every platform.
//! * [`serialize_commands_with_delay_prefixes`] — same, but a plain
//!   `DELAY : <ms>` (no randomize, ms > 0) immediately followed by another
//!   command folds into the recorder's `"<ms> : <line>"` prefix form, which
//!   the parser reads back as `DelayCommand` + command.
//! * [`write_commands_to_file`] — the `.mcr` save path.
//! * [`CompiledExeSettings`] / [`parse_compiled_exe_trailer`] /
//!   [`extract_compiled_exe_trailer`] / [`serialize_with_trailer`] — the
//!   `abortkey=…;pausekey=…;hideplaybox=…;blockinput=…` trailer
//!.
//!
//! Round-trip notes (intentional normalizations, all parse-equivalent):
//! * `"500 : DELAY"` parses to `DelayCommand(500)` and serializes back as
//!   `"DELAY : 500"` — the two source forms are not distinguished.
//! * Blank/whitespace lines and unknown commands never reach the command
//!   list, so they cannot be re-emitted.
//! * Commands whose `to_line()` is lossy by design (e.g. `REPEAT`'s raw
//!   `PromptText`) serialize the same flawed text the specified
//!   `ToString()` produces.

use std::io;
use std::path::Path;

use crate::command::{parse_integer, SharedCommand};
use crate::primitives::{culture_starts_with, HotkeyModifiers};
use crate::settings::Settings;

/// Serialize commands to `.mcr` text: `to_line()` + `'\n'` per command,
/// LF newlines (see module docs). Mirror of the specified
/// `w.WriteLine(c.ToString())` loop.
pub fn serialize_commands(commands: &[SharedCommand]) -> String {
    let mut out = String::new();
    for cmd in commands {
        // Recover poisoned guards like `collection::to_lines` — a
        // panicked command must not silently vanish from a saved .mcr.
        let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
        out.push_str(&c.to_line());
        out.push('\n');
    }
    out
}

/// [`serialize_commands`] with the `<int> : ` delay-prefix form: a command
/// reporting [`MacroCommand::delay_prefix_ms`] (plain `DELAY : <ms>`,
/// ms > 0, no randomize) that is immediately followed by another command is
/// written as `"<ms> : <next to_line>"` instead of two lines. A trailing or
/// randomizing/zero delay keeps its own `DELAY : …` line.
pub fn serialize_commands_with_delay_prefixes(commands: &[SharedCommand]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < commands.len() {
        // The guard is dropped at the end of this statement so the `next`
        // lock below can never deadlock on a duplicated SharedCommand.
        let ms = commands[i]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .delay_prefix_ms();
        if let Some(ms) = ms {
            if let Some(next) = commands.get(i + 1) {
                // The guard is dropped at the end of this statement so
                // the `commands[i]` lock below can never deadlock on a
                // duplicated SharedCommand.
                let line = {
                    let n = next.lock().unwrap_or_else(|e| e.into_inner());
                    n.to_line()
                };
                out.push_str(&format!("{ms} : {line}\n"));
                i += 2;
                continue;
            }
        }
        {
            let c = commands[i].lock().unwrap_or_else(|e| e.into_inner());
            out.push_str(&c.to_line());
            out.push('\n');
        }
        i += 1;
    }
    out
}

/// Write `commands` to `path` as `.mcr` text — [`serialize_commands`]
/// output with `Environment.NewLine` line endings (CRLF on Windows, LF
/// elsewhere), UTF-8, no BOM. Mirrors the specified `StreamWriter(path)` +
/// `WriteLine` save; IO errors propagate.
pub fn write_commands_to_file(
    path: impl AsRef<Path>,
    commands: &[SharedCommand],
) -> io::Result<()> {
    // `StreamWriter.WriteLine(c.ToString())`: the platform newline is
    // the line TERMINATOR only — a `'\n'` embedded inside a `to_line()`
    // (unescaped label/caption/filename fields) stays LF. A global
    // `replace('\n', newline)` would corrupt those on Windows.
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    let mut out = String::new();
    for cmd in commands {
        let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
        out.push_str(&c.to_line());
        out.push_str(newline);
    }
    // Atomic tmp+rename (symlink/permission-preserving): a plain
    // `fs::write` truncates the user's only copy before writing, so a
    // crash or full disk mid-save destroys the macro.
    crate::settings_store::write_file_atomic(path.as_ref(), out.as_bytes())
}

// ---------------------------------------------------------------------------
// Compiled-EXE trailer
// ---------------------------------------------------------------------------

/// Settings trailer appended after the command lines when compiling a macro
/// to a standalone EXE — the specification:
/// `abortkey=N;abortkeymod=N;pausekey=N;pausekeymod=N;hideplaybox=0|1;blockinput=0|1`
/// (no trailing newline; the runner finds it as the last line starting with
/// `"abortkey="`). Field names mirror [`Settings`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledExeSettings {
    /// `abortkey` — VK code that aborts playback.
    pub abort_play_key: i32,
    pub abort_play_key_mod: HotkeyModifiers,
    /// `pausekey` — VK code that pauses/resumes playback.
    pub pause_play_key: i32,
    pub pause_play_key_mod: HotkeyModifiers,
    /// `hideplaybox` — hide the playback progress window.
    pub hide_play_wnd: bool,
    /// `blockinput` — block user input during playback.
    pub block_input_on_playback: bool,
}

impl Default for CompiledExeSettings {
    /// Same defaults as [`Settings::default`] (Q/Ctrl abort, P/Ctrl pause).
    fn default() -> Self {
        let s = Settings::default();
        Self {
            abort_play_key: s.abort_play_key,
            abort_play_key_mod: s.abort_play_key_mod,
            pause_play_key: s.pause_play_key,
            pause_play_key_mod: s.pause_play_key_mod,
            hide_play_wnd: s.hide_play_wnd,
            block_input_on_playback: s.block_input_on_playback,
        }
    }
}

/// Trailer hotkey values get the same representable-range treatment
/// as the settings-store load (`sanitize_loaded_settings`): a VK is
/// a byte code (0 = unbound), so a hand-crafted `abortkey=999999`
/// can never register and must not reach the runner as a phantom
/// chord that silently never fires — it drops to unbound, exactly
/// like a garbage `AbortPlayKey` in settings.json. The LWin/RWin
/// codes 91/92 drop the same way, as in the settings store: no
/// capture control can produce them (a bare Win press is the Win
/// modifier) and they render as "None" there, yet a hand-edited
/// trailer armed the Win key itself in the runner — an invisible
/// binding. Modifier values mask to the four real flags
/// (Alt|Control|Shift|Win) so chord equality/display match what
/// registration arms. Everything else the compiler itself writes
/// (VK 0..=255, mods 0..=15) passes through untouched.
fn sanitize_trailer_vk(vk: i32) -> i32 {
    if (0..=255).contains(&vk) && vk != 91 && vk != 92 {
        vk
    } else {
        0
    }
}

fn sanitize_trailer_mods(mods: HotkeyModifiers) -> HotkeyModifiers {
    HotkeyModifiers(mods.0 & 0xF)
}

impl From<&Settings> for CompiledExeSettings {
    fn from(s: &Settings) -> Self {
        Self {
            abort_play_key: sanitize_trailer_vk(s.abort_play_key),
            abort_play_key_mod: sanitize_trailer_mods(s.abort_play_key_mod),
            pause_play_key: sanitize_trailer_vk(s.pause_play_key),
            pause_play_key_mod: sanitize_trailer_mods(s.pause_play_key_mod),
            hide_play_wnd: s.hide_play_wnd,
            block_input_on_playback: s.block_input_on_playback,
        }
    }
}

impl CompiledExeSettings {
    /// The trailer line exactly as the specification writes it —
    /// `string.Format("abortkey={0};abortkeymod={1};pausekey={2};pausekeymod={3};hideplaybox={4};blockinput={5}", …)`
    /// with bools as `"1"`/`"0"` and NO trailing newline. Hotkey
    /// values are written in the same sanitized ranges every
    /// reader applies (`sanitize_trailer_vk`/`_mods`, as in
    /// `From<&Settings>`): the fields are pub and callers set them
    /// directly (e.g. an explicit `-1` unbind), so emitting them
    /// verbatim produced payload text (`abortkey=-1`,
    /// `abortkeymod=999999`) that the runner read back as a
    /// different value (0 / masked) than the text stated.
    /// Representable values are byte-identical to the verbatim form.
    pub fn trailer_line(&self) -> String {
        format!(
            "abortkey={};abortkeymod={};pausekey={};pausekeymod={};hideplaybox={};blockinput={}",
            sanitize_trailer_vk(self.abort_play_key),
            sanitize_trailer_mods(self.abort_play_key_mod).0,
            sanitize_trailer_vk(self.pause_play_key),
            sanitize_trailer_mods(self.pause_play_key_mod).0,
            if self.hide_play_wnd { "1" } else { "0" },
            if self.block_input_on_playback {
                "1"
            } else {
                "0"
            },
        )
    }
}

/// Parse one trailer line. NOTE: the real `extp_etl` the specification
/// `ReadSettings` is POSITIONAL — `array[0].Substring(9)` …
/// `array[5].Substring(11)` with throwing `int.Parse` and no key
/// names. This keyed/lenient parse is the documented I16 divergence.
/// `hideplaybox`/`blockinput` are the specified
/// `Substring == "1"` string compare (only the exact byte `1` is true —
/// `hideplaybox=01`, `hideplaybox= 1`, `hideplaybox=2` are all false),
/// and the `*mod` values cast to [`HotkeyModifiers`]. Missing keys keep
/// [`CompiledExeSettings::default`]. Returns `None` unless the raw line
/// starts with `"abortkey="` under the runner's culture-aware
/// `StartsWith` gate (collation-ignorables skipped, e.g.
/// `"abortk\u{AD}ey="` still matches).
pub fn parse_compiled_exe_trailer(line: &str) -> Option<CompiledExeSettings> {
    // NO trim — extp_etl the specification passes the raw `Split("\n")` line
    // (a trailing `\r` survives) to `ReadSettings`, whose
    // `Substring == "1"` bool compares see it: `blockinput=1\r` is
    // FALSE in the specified behaviour. Only the numeric keys tolerate whitespace
    // (`int.Parse`/`TryParse` allow it).
    if !culture_starts_with(line, "abortkey=") {
        return None;
    }
    let mut s = CompiledExeSettings::default();
    for part in line.split(';').filter(|p| !p.is_empty()) {
        // `part.Split('=', 2)` — at most two fields, so a value may
        // contain '=' (it then fails int.TryParse and is skipped).
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        // extp_etl `Substring == "1"` exact string compare — like
        // `apply_compiled_exe_trailer`, these bypass the int.TryParse
        // gate so a non-numeric value still ASSIGNS false.
        match key {
            "hideplaybox" => {
                s.hide_play_wnd = value == "1";
                continue;
            }
            "blockinput" => {
                s.block_input_on_playback = value == "1";
                continue;
            }
            _ => {}
        }
        // int.TryParse semantics: the shared .NET integer grammar
        // (IsWhite-only padding, trailing-NUL compat).
        let Some(v) = parse_integer(value).map(|v| v as i32) else {
            continue;
        };
        match key {
            "abortkey" => s.abort_play_key = sanitize_trailer_vk(v),
            "pausekey" => s.pause_play_key = sanitize_trailer_vk(v),
            "abortkeymod" => s.abort_play_key_mod = sanitize_trailer_mods(HotkeyModifiers(v)),
            "pausekeymod" => s.pause_play_key_mod = sanitize_trailer_mods(HotkeyModifiers(v)),
            _ => {}
        }
    }
    Some(s)
}

/// The raw trailer line of a compiled-EXE payload — the last `'\n'`-split
/// line starting with `"abortkey="` (same culture-aware `StartsWith`
/// gate as [`parse_compiled_exe_trailer`]) — or `None`.
pub fn compiled_exe_trailer_line(payload: &str) -> Option<String> {
    payload
        .split('\n')
        .rfind(|l| culture_starts_with(l, "abortkey="))
        .map(str::to_string)
}

/// Apply a raw trailer line to persisted [`Settings`] — the
/// the specification `ApplySettings` contract: only keys actually
/// present in the line are overwritten; absent keys keep the user's
/// loaded settings (unlike [`CompiledExeSettings`] which defaults the
/// missing ones).
pub fn apply_compiled_exe_trailer(settings: &mut Settings, line: &str) {
    // Same no-trim rule as `parse_compiled_exe_trailer` — the specified
    // `Substring == "1"` sees the raw line including any `\r`.
    if !culture_starts_with(line, "abortkey=") {
        return;
    }
    for part in line.split(';').filter(|p| !p.is_empty()) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        // extp_etl `Substring == "1"` exact string compare — these two
        // keys bypass the int.TryParse gate entirely, so a non-numeric
        // value still ASSIGNS false (unlike the numeric keys, which
        // skip). Checked before the parse below.
        match key {
            "hideplaybox" => {
                settings.hide_play_wnd = value == "1";
                continue;
            }
            "blockinput" => {
                settings.block_input_on_playback = value == "1";
                continue;
            }
            _ => {}
        }
        let Some(v) = parse_integer(value).map(|v| v as i32) else {
            continue;
        };
        match key {
            "abortkey" => settings.abort_play_key = sanitize_trailer_vk(v),
            "pausekey" => settings.pause_play_key = sanitize_trailer_vk(v),
            "abortkeymod" => {
                settings.abort_play_key_mod = sanitize_trailer_mods(HotkeyModifiers(v))
            }
            "pausekeymod" => {
                settings.pause_play_key_mod = sanitize_trailer_mods(HotkeyModifiers(v))
            }
            _ => {}
        }
    }
}

/// Split a compiled-EXE payload into `(macro_text, settings)` — the
/// `extp_etl` the specification line loop: EVERY `'\n'`-separated line
/// starting with `"abortkey="` is consumed by `ReadSettings` (each call
/// overwrites all six fields, so the LAST one wins wholesale) and every
/// other line — before, between, and after trailers — is macro text.
/// Lines are re-joined with `'\n'`. No trailer -> `(payload, None)`.
pub fn extract_compiled_exe_trailer(payload: &str) -> (String, Option<CompiledExeSettings>) {
    let lines: Vec<&str> = payload.split('\n').collect();
    let mut last_trailer = None;
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        if culture_starts_with(line, "abortkey=") {
            last_trailer = Some(i);
        } else {
            kept.push(line);
        }
    }
    match last_trailer {
        Some(idx) => (kept.join("\n"), parse_compiled_exe_trailer(lines[idx])),
        None => (payload.to_string(), None),
    }
}

/// Serialize for compile-to-EXE: command lines (`serialize_commands`,
/// each `to_line()` + `'\n'`) followed by the settings trailer with NO
/// trailing newline — byte-for-byte the the specification resource layout.
pub fn serialize_with_trailer(
    commands: &[SharedCommand],
    settings: &CompiledExeSettings,
) -> String {
    let mut out = serialize_commands(commands);
    out.push_str(&settings.trailer_line());
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::MacroCommand;
    use crate::commands::flow::{CommentCommand, EndIfCommand, GotoCommand, LabelCommand};
    use crate::commands::input::{DelayCommand, KeyboardCommand, MouseCommand, TypeTextCommand};
    use crate::commands::misc::{MessageBoxCommand, UrlCommand};
    use crate::commands_if::IfClipboardCommand;
    use crate::mcr;
    use crate::primitives::{
        ClipboardCompareType, CoordinatesMode, KeyboardEventType, MouseEventCodes,
    };
    use std::sync::{Arc, Mutex};

    fn cmd(c: impl MacroCommand + 'static) -> SharedCommand {
        Arc::new(Mutex::new(c))
    }

    fn delay(ms: i32) -> SharedCommand {
        cmd(DelayCommand {
            pause_in_milliseconds: ms,
            randomize: false,
            randomize_milliseconds: 0,
        })
    }

    // ---------- golden: serialize_commands ----------

    #[test]
    fn serialize_commands_golden_lines() {
        let commands = vec![
            cmd(LabelCommand {
                label_name: "start".into(),
            }),
            cmd(CommentCommand { text: "hi".into() }),
            cmd(GotoCommand {
                label_name: "start".into(),
            }),
            cmd(EndIfCommand),
            cmd(DelayCommand {
                pause_in_milliseconds: 500,
                randomize: false,
                randomize_milliseconds: 0,
            }),
            cmd(DelayCommand {
                pause_in_milliseconds: 250,
                randomize: true,
                randomize_milliseconds: 100,
            }),
            cmd(MouseCommand {
                mouse_x: -10,
                mouse_y: 20,
                mouse_event_code: MouseEventCodes::Click,
                wheel_delta: 0,
                use_current_position_ignore_xy: false,
                coordinates_mode: CoordinatesMode::RelativeToForegroundWnd,
                randomize_coordinates_by: 5,
            }),
            cmd(KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyPress,
            }),
            cmd(TypeTextCommand {
                text: "hello".into(),
            }),
        ];
        assert_eq!(
            serialize_commands(&commands),
            "LABEL : start\n\
             COMMENT : hi\n\
             GOTO : start\n\
             ENDIF\n\
             DELAY : 500\n\
             DELAY : 250 : 1 : 100\n\
             Mouse : R-10 : R20 : Click : 0 : 0 : 5\n\
             Keyboard : A : KeyPress\n\
             TYPE TEXT : hello\n"
        );
    }

    #[test]
    fn serialize_commands_empty_is_empty() {
        assert_eq!(serialize_commands(&[]), "");
    }

    // ---------- golden: escaping (asymmetric per command, preserved) ----------

    #[test]
    fn serialize_escapes_match_csharp_asymmetries() {
        // MESSAGE BOX / TYPE TEXT: full escape_text chain.
        assert_eq!(
            serialize_commands(&[cmd(MessageBoxCommand {
                message_text: "a : b\nc\rd".into()
            })]),
            "MESSAGE BOX : a :: b{#crlf#}cd\n"
        );
        // IF CLIPBOARD EQUALS: same chain + flag + compare type.
        assert_eq!(
            serialize_commands(&[cmd(IfClipboardCommand {
                compared_text: "x : y".into(),
                contains: true,
                not_equals: true,
                compare_type: ClipboardCompareType::Contains,
            })]),
            "IF CLIPBOARD EQUALS : x :: y : 1 : 1\n"
        );
    }

    // ---------- golden: delay-prefix writer ----------

    #[test]
    fn delay_prefix_writer_folds_plain_positive_delay() {
        let commands = vec![
            delay(100),
            cmd(MouseCommand {
                mouse_x: 10,
                mouse_y: 20,
                mouse_event_code: MouseEventCodes::Click,
                wheel_delta: 0,
                use_current_position_ignore_xy: false,
                coordinates_mode: CoordinatesMode::Absolute,
                randomize_coordinates_by: 0,
            }),
            cmd(DelayCommand {
                pause_in_milliseconds: 250,
                randomize: true,
                randomize_milliseconds: 50,
            }),
            cmd(KeyboardCommand {
                key_code: 13,
                key_event_type: KeyboardEventType::KeyPress,
            }),
            delay(0), // non-positive: no prefix equivalent
            cmd(EndIfCommand),
            delay(500), // trailing delay keeps its own line
        ];
        assert_eq!(
            serialize_commands_with_delay_prefixes(&commands),
            "100 : Mouse : 10 : 20 : Click : 0 : 0 : 0\n\
             DELAY : 250 : 1 : 50\n\
             Keyboard : Enter : KeyPress\n\
             DELAY : 0\n\
             ENDIF\n\
             DELAY : 500\n"
        );
        // Plain serializer never folds.
        assert!(serialize_commands(&commands).starts_with("DELAY : 100\nMouse :"));
    }

    #[test]
    fn delay_prefix_writer_delay_before_delay() {
        // `500 : DELAY : 250` parses back to Delay(500) + Delay(250).
        let commands = vec![delay(500), delay(250), cmd(EndIfCommand)];
        assert_eq!(
            serialize_commands_with_delay_prefixes(&commands),
            "500 : DELAY : 250\nENDIF\n"
        );
    }

    // ---------- golden: write_commands_to_file ----------

    #[test]
    fn write_commands_to_file_writes_lf_text() {
        let path = std::env::temp_dir().join(format!("mcr_write_test_{}.mcr", std::process::id()));
        let commands = vec![
            cmd(LabelCommand {
                label_name: "a".into(),
            }),
            cmd(EndIfCommand),
        ];
        write_commands_to_file(&path, &commands).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "LABEL : a\nENDIF\n"
        );
        assert!(!std::fs::read(&path).unwrap().contains(&b'\r'));
        std::fs::remove_file(&path).ok();
    }

    // ---------- compiled-EXE trailer ----------

    #[test]
    fn trailer_parse_and_serialize_golden() {
        // Verbatim trailer from tests/fixtures/mcr/15-compiled-exe-trailer.mcr.
        let s = parse_compiled_exe_trailer(
            "abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1",
        )
        .unwrap();
        assert_eq!(s.abort_play_key, 81);
        assert_eq!(s.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.pause_play_key, 80);
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::CONTROL);
        assert!(!s.hide_play_wnd);
        assert!(s.block_input_on_playback);
        assert_eq!(
            s.trailer_line(),
            "abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1"
        );
    }

    #[test]
    fn trailer_parse_is_lenient_and_gated() {
        // Not a trailer line.
        assert_eq!(parse_compiled_exe_trailer("DELAY : 500"), None);
        assert_eq!(parse_compiled_exe_trailer("xabortkey=1"), None);
        // Unknown keys, bad ints and missing keys are skipped (defaults kept).
        let s =
            parse_compiled_exe_trailer("abortkey=65;bogus=1;pausekey=xx;hideplaybox=7").unwrap();
        assert_eq!(s.abort_play_key, 65);
        assert_eq!(s.pause_play_key, Settings::default().pause_play_key);
        // extp_etl `Substring == "1"`: only the exact byte `1` is true.
        assert!(!s.hide_play_wnd); // "7" != "1"
        let s = parse_compiled_exe_trailer("abortkey=1;hideplaybox=1;blockinput=01").unwrap();
        assert!(s.hide_play_wnd);
        assert!(!s.block_input_on_playback); // "01" != "1"
                                             // Value containing '=' fails int.TryParse like the specified.
        let s = parse_compiled_exe_trailer("abortkey=1=2").unwrap();
        assert_eq!(s.abort_play_key, Settings::default().abort_play_key);
        // int.TryParse grammar: NBSP padding fails (key skipped,
        // default kept) while a trailing NUL parses — Rust
        // `trim()` + `parse::<i32>()` inverted both.
        let s = parse_compiled_exe_trailer("abortkey=\u{A0}65;pausekey=80\0").unwrap();
        assert_eq!(s.abort_play_key, Settings::default().abort_play_key);
        assert_eq!(s.pause_play_key, 80);
    }

    #[test]
    fn trailer_gate_is_culture_aware_starts_with() {
        // `StartsWith` is culture-sensitive: collation-ignorable chars
        // (soft hyphen U+00AD) are skipped on both sides, so
        // `"abortk\u{AD}ey="` still opens the trailer — an ordinal
        // `starts_with` would reject it. (The corrupted first key then
        // fails the keyed match like any unknown key; later keys still
        // parse.)
        let s = parse_compiled_exe_trailer("abortk\u{AD}ey=9;pausekey=80;hideplaybox=1").unwrap();
        assert_eq!(s.pause_play_key, 80);
        assert_eq!(s.abort_play_key, Settings::default().abort_play_key);
        assert!(s.hide_play_wnd);
        // The same gate drives the other three call sites.
        assert_eq!(
            compiled_exe_trailer_line("DELAY : 5\nabortk\u{AD}ey=1"),
            Some("abortk\u{AD}ey=1".to_string())
        );
        let mut settings = Settings::default();
        settings.hide_play_wnd = false;
        apply_compiled_exe_trailer(&mut settings, "abortk\u{AD}ey=1;hideplaybox=1");
        assert!(settings.hide_play_wnd);
        let (text, parsed) = extract_compiled_exe_trailer("abortk\u{AD}ey=x;pausekey=80\nENDIF\n");
        assert_eq!(text, "ENDIF\n");
        assert_eq!(parsed.unwrap().pause_play_key, 80);
    }

    #[test]
    fn apply_trailer_bool_keys_assign_false_on_garbage() {
        // extp_etl `Substring == "1"` has no int.TryParse gate on the
        // bool keys — a non-numeric value still assigns false over a
        // previously-true setting (unlike numeric keys, which skip).
        let mut s = Settings::default();
        s.hide_play_wnd = true;
        s.block_input_on_playback = true;
        apply_compiled_exe_trailer(&mut s, "abortkey=1;hideplaybox=abc;blockinput=xyz");
        assert!(!s.hide_play_wnd);
        assert!(!s.block_input_on_playback);
        // Numeric keys still skip on unparseable values.
        s.abort_play_key = 77;
        apply_compiled_exe_trailer(&mut s, "abortkey=abc;pausekey=80");
        assert_eq!(s.abort_play_key, 77);
        assert_eq!(s.pause_play_key, 80);
    }

    #[test]
    fn extract_trailer_splits_last_abortkey_line() {
        let payload = "LABEL : a\nENDIF\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1\n";
        let (text, settings) = extract_compiled_exe_trailer(payload);
        // Lines after the trailer stay in the macro text — the trailing
        // '\n' leaves an empty final segment, joined like any other line.
        assert_eq!(text, "LABEL : a\nENDIF\n");
        assert!(settings.unwrap().block_input_on_playback);
        // No trailer -> whole payload is macro text.
        let (text, settings) = extract_compiled_exe_trailer("ENDIF\n");
        assert_eq!(text, "ENDIF\n");
        assert_eq!(settings, None);
        // EVERY abortkey= line is consumed as settings (extp_etl's line
        // loop); the LAST one wins wholesale and none reach macro text.
        let (text, settings) = extract_compiled_exe_trailer("abortkey=1\nabortkey=2");
        assert_eq!(text, "");
        assert_eq!(settings.unwrap().abort_play_key, 2);
        // Lines AFTER the trailer are still macro text — the specified
        // iterates every line and only `abortkey=` lines become settings.
        let (text, settings) = extract_compiled_exe_trailer("abortkey=2\nDELAY : 5");
        assert_eq!(text, "DELAY : 5");
        assert_eq!(settings.unwrap().abort_play_key, 2);
    }

    #[test]
    fn trailer_writer_canonicalizes_out_of_range_hotkeys_like_parser() {
        // Every other trailer entry point sanitizes to the
        // representable ranges (`From<&Settings>`, parse, apply):
        // VKs outside 0..=255 drop to unbound 0 and modifiers mask
        // to the four real flags. The writer was the odd one out —
        // a directly-constructed settings value (e.g. the compile
        // CLI's explicit `--abortkey=-1` unbind, or any caller
        // setting the pub fields) was emitted verbatim, so the
        // payload text disagreed with what the runner would read
        // back (`abortkey=-1`/`999999` -> 0, `abortkeymod=999999`
        // -> masked). The written trailer must already be the
        // canonical form the parser produces.
        let settings = CompiledExeSettings {
            abort_play_key: -1,
            abort_play_key_mod: HotkeyModifiers(999_999),
            pause_play_key: 999_999,
            pause_play_key_mod: HotkeyModifiers(-8),
            hide_play_wnd: true,
            block_input_on_playback: false,
        };
        assert_eq!(
            settings.trailer_line(),
            format!(
                "abortkey=0;abortkeymod={};pausekey=0;pausekeymod={};\
                 hideplaybox=1;blockinput=0",
                999_999 & 0xF,
                -8 & 0xF
            )
        );
        // Serialize -> extract round-trips to the sanitized value,
        // not to a second, different interpretation of the text.
        let payload = serialize_with_trailer(&[delay(5)], &settings);
        let (text, parsed) = extract_compiled_exe_trailer(&payload);
        assert_eq!(text, "DELAY : 5");
        let parsed = parsed.unwrap();
        assert_eq!(parsed.abort_play_key, 0);
        assert_eq!(parsed.abort_play_key_mod.0, 999_999 & 0xF);
        assert_eq!(parsed.pause_play_key, 0);
        assert_eq!(parsed.pause_play_key_mod.0, -8 & 0xF);
        assert!(parsed.hide_play_wnd);
        assert!(!parsed.block_input_on_playback);
        // In-range values (incl. VK 0 = unbound, OEM 255, all four
        // modifier flags) are written byte-identically to before.
        let ok = CompiledExeSettings {
            abort_play_key: 255,
            abort_play_key_mod: HotkeyModifiers(15),
            pause_play_key: 0,
            pause_play_key_mod: HotkeyModifiers(0),
            hide_play_wnd: false,
            block_input_on_playback: true,
        };
        assert_eq!(
            ok.trailer_line(),
            "abortkey=255;abortkeymod=15;pausekey=0;pausekeymod=0;\
             hideplaybox=0;blockinput=1"
        );
    }

    #[test]
    fn serialize_with_trailer_matches_compile_macro_layout() {
        let commands = vec![
            cmd(DelayCommand {
                pause_in_milliseconds: 500,
                randomize: false,
                randomize_milliseconds: 0,
            }),
            cmd(KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyPress,
            }),
        ];
        let settings = CompiledExeSettings {
            abort_play_key: 81,
            abort_play_key_mod: HotkeyModifiers::CONTROL,
            pause_play_key: 80,
            pause_play_key_mod: HotkeyModifiers::CONTROL,
            hide_play_wnd: false,
            block_input_on_playback: true,
        };
        // Commands each get "\n"; trailer has NO trailing newline.
        assert_eq!(
            serialize_with_trailer(&commands, &settings),
            "DELAY : 500\nKeyboard : A : KeyPress\n\
             abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=1"
        );
    }

    // ---------- round-trip ----------

    /// Tolerant per-line parse (the collection's "never an error" contract):
    /// lines that error are skipped. `mcr::parse_commands` auto-registers the
    /// full `command_parsers` registry, so delay prefixes and every command
    /// family are covered; per-line isolation keeps malformed lines (fixture
    /// 16) from aborting the sweep.
    fn parse_tolerant(text: &str) -> Vec<SharedCommand> {
        let mut out = Vec::new();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(cmds) = mcr::parse_commands(line) {
                out.extend(cmds);
            }
        }
        out
    }

    #[test]
    fn roundtrip_serialize_parse_serialize_is_stable() {
        let commands = vec![
            cmd(MessageBoxCommand {
                message_text: "a : b\nc".into(),
            }),
            // NB: OPEN WEBSITE's to_line writes the URL raw — an embedded
            // " : " would not survive the parser (preserved C# flaw).
            cmd(UrlCommand {
                url: "https://example.com/x".into(),
            }),
            cmd(IfClipboardCommand {
                compared_text: "clip".into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::Equals,
            }),
        ];
        let text1 = serialize_commands(&commands);
        let parsed = parse_tolerant(&text1);
        assert_eq!(parsed.len(), 3);
        let text2 = serialize_commands(&parsed);
        // Full registry: every command round-trips byte-identically.
        assert_eq!(text2, text1);
        assert_eq!(serialize_commands(&parse_tolerant(&text2)), text2);
    }

    #[test]
    fn roundtrip_misc_commands_parse_back_identically() {
        let commands = vec![
            cmd(MessageBoxCommand {
                message_text: "plain".into(),
            }),
            cmd(UrlCommand {
                url: "https://example.com".into(),
            }),
        ];
        let text = serialize_commands(&commands);
        let parsed = parse_tolerant(&text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(serialize_commands(&parsed), text);
    }

    /// Fixture sweep: for every `.mcr` corpus file, iterating
    /// `serialize . parse_tolerant` must converge to a fixpoint. Lossy-by-C#-design
    /// commands (`OPEN WEBSITE` text containing a raw `" : "`)
    /// may need one normalization pass — the first re-parse truncates at the
    /// unescaped separator — after which the text is stable.
    ///
    /// Intentional normalizations vs the raw fixture bytes (documented, all
    /// parse-equivalent):
    /// * `"500 : DELAY"` -> `"DELAY : 500"` (the delay-prefix and bare forms
    ///   are not distinguished once parsed).
    /// * Lines that fail to parse (fixture 16's malformed edge cases, bare
    ///   `LABEL`/`COMMENT`, unknown commands) drop out on the first pass.
    /// * Commands with lossy `to_line()` by C# design (`REPEAT` raw
    ///   `PromptText`, unescaped `" : "` in `OPEN WEBSITE`)
    ///   serialize the same flawed text the specified writes — and re-parse
    ///   corrupted exactly like the specified would.
    #[test]
    fn fixture_corpus_roundtrip_fixpoint() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/mcr");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "mcr") {
                continue;
            }
            // `File.OpenText` semantics so BOM/UTF-16 fixtures decode.
            let text = crate::mcr::read_text_csharp(path.to_str().unwrap()).unwrap();
            let mut current = serialize_commands(&parse_tolerant(&text));
            let mut passes = 0;
            loop {
                let next = serialize_commands(&parse_tolerant(&current));
                passes += 1;
                if next == current {
                    break;
                }
                assert!(
                    passes < 10,
                    "no fixpoint after {passes} passes for {}",
                    path.display()
                );
                current = next;
            }
            checked += 1;
        }
        assert!(
            checked >= 15,
            "expected the full fixture corpus, got {checked}"
        );
    }

    /// Fixture 15 end-to-end: commands serialize to the exact file bytes
    /// minus the trailer, and the trailer round-trips through
    /// `extract_compiled_exe_trailer`.
    #[test]
    fn fixture_15_compiled_exe_layout() {
        let payload = include_str!("../../../tests/fixtures/mcr/15-compiled-exe-trailer.mcr");
        let (macro_text, settings) = extract_compiled_exe_trailer(payload);
        assert_eq!(
            macro_text,
            // Trailing '\n' — the fixture's final newline leaves an
            // empty post-trailer segment, kept like the specified line loop.
            "DELAY : 500\nMouse : 100 : 200 : Click : 0 : 0 : 0\nKeyboard : A : KeyPress\nTYPE TEXT : hello{#crlf#}world :: !\n"
        );
        let settings = settings.unwrap();
        assert_eq!(
            settings.trailer_line(),
            payload.trim_end().rsplit('\n').next().unwrap()
        );
    }
}

// ---------- poisoned-mutex recovery ----------
//
// Every serializer locks each `SharedCommand` with
// `unwrap_or_else(|e| e.into_inner())`: a command whose `process()` (or any
// other holder) panicked mid-lock leaves a poisoned mutex, and the writer
// must still emit that command's line rather than skipping it (a skipped
// line would silently drop the command from a saved .mcr). These tests
// poison the guard on purpose and assert the line survives.

#[cfg(test)]
mod poison_tests {
    use super::*;
    use crate::command::MacroCommand;
    use crate::commands::flow::{CommentCommand, LabelCommand};
    use crate::commands::input::{DelayCommand, KeyboardCommand};
    use crate::primitives::KeyboardEventType;
    use std::sync::{Arc, Mutex};

    fn cmd(c: impl MacroCommand + 'static) -> SharedCommand {
        Arc::new(Mutex::new(c))
    }

    fn delay(ms: i32) -> SharedCommand {
        cmd(DelayCommand {
            pause_in_milliseconds: ms,
            randomize: false,
            randomize_milliseconds: 0,
        })
    }

    fn label(name: &str) -> SharedCommand {
        cmd(LabelCommand {
            label_name: name.to_string(),
        })
    }

    fn key(vk: i32) -> SharedCommand {
        cmd(KeyboardCommand {
            key_code: vk,
            key_event_type: KeyboardEventType::KeyDown,
        })
    }

    fn comment(text: &str) -> SharedCommand {
        cmd(CommentCommand {
            text: text.to_string(),
        })
    }

    /// Poison `shared`'s mutex: panic while holding the guard so the next
    /// `lock()` returns `Err(PoisonError)`.
    fn poison(shared: &SharedCommand) {
        let inner = shared.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = inner.lock().unwrap();
            panic!("intentional mutex poison");
        }));
        // Sanity: the mutex really is poisoned now.
        assert!(shared.lock().is_err());
    }

    #[test]
    fn serialize_commands_recovers_poisoned_command() {
        let poisoned_label = label("a");
        poison(&poisoned_label);
        let commands = vec![poisoned_label, key(65)];
        assert_eq!(
            serialize_commands(&commands),
            "LABEL : a\nKeyboard : A : KeyDown\n"
        );
    }

    #[test]
    fn serialize_commands_with_delay_prefixes_recovers_both_locks() {
        // The delay-prefix path locks the command TWICE per iteration: once
        // for `delay_prefix_ms()` and once for `to_line()` — plus a lock on
        // the NEXT command for the folded line. Poison every participant.
        let poisoned_delay = delay(500);
        let poisoned_next = key(66);
        poison(&poisoned_delay);
        poison(&poisoned_next);
        let commands = vec![poisoned_delay, poisoned_next];
        assert_eq!(
            serialize_commands_with_delay_prefixes(&commands),
            "500 : Keyboard : B : KeyDown\n"
        );
    }

    #[test]
    fn serialize_commands_with_delay_prefixes_recovers_plain_branch() {
        // A poisoned non-delay command takes the else-branch single lock.
        let poisoned_comment = comment("still here");
        poison(&poisoned_comment);
        let commands = vec![poisoned_comment];
        assert_eq!(
            serialize_commands_with_delay_prefixes(&commands),
            "COMMENT : still here\n"
        );
    }

    #[test]
    fn write_commands_to_file_recovers_poisoned_command() {
        let path =
            std::env::temp_dir().join(format!("mcr_write_poison_{}.mcr", std::process::id()));
        // Remove the temp file even when an assertion below panics.
        struct TempFile(std::path::PathBuf);
        impl Drop for TempFile {
            fn drop(&mut self) {
                std::fs::remove_file(&self.0).ok();
            }
        }
        let _cleanup = TempFile(path.clone());
        let poisoned = label("keepme");
        poison(&poisoned);
        let commands = vec![poisoned, delay(0)];
        write_commands_to_file(&path, &commands).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                "LABEL : keepme\nDELAY : 0{}",
                if cfg!(windows) { "\r\n" } else { "\n" }
            )
        );
    }

    #[test]
    fn trailer_garbage_hotkey_values_sanitize_like_settings_load() {
        // A hand-crafted trailer bypassed the settings-load
        // sanitize: `abortkey=999999` reached the runner as a chord
        // that can never register (abort silently dead), and
        // garbage modifier bits made the chord compare unequal to
        // the identical visible chord. Both trailer entry points —
        // and the writer-side conversion — now apply the same
        // representable ranges as `sanitize_loaded_settings`,
        // while in-range values (incl. VK 0 = unbound and OEM
        // codes) pass through untouched.
        let line = "abortkey=999999;abortkeymod=999999;pausekey=-1;pausekeymod=-8";
        let parsed = parse_compiled_exe_trailer(line).unwrap();
        assert_eq!(parsed.abort_play_key, 0);
        assert_eq!(parsed.abort_play_key_mod.0, 999_999 & 0xF);
        assert_eq!(parsed.pause_play_key, 0);
        assert_eq!(parsed.pause_play_key_mod.0, -8 & 0xF);

        let mut settings = Settings::default();
        apply_compiled_exe_trailer(&mut settings, line);
        assert_eq!(settings.abort_play_key, 0);
        assert_eq!(settings.abort_play_key_mod.0, 999_999 & 0xF);
        assert_eq!(settings.pause_play_key, 0);
        assert_eq!(settings.pause_play_key_mod.0, -8 & 0xF);

        let ok = parse_compiled_exe_trailer("abortkey=226;abortkeymod=15;pausekey=0;pausekeymod=0")
            .unwrap();
        assert_eq!(ok.abort_play_key, 226);
        assert_eq!(ok.abort_play_key_mod.0, 15);
        assert_eq!(ok.pause_play_key, 0);
        assert_eq!(ok.pause_play_key_mod.0, 0);

        let garbage = Settings {
            abort_play_key: 1000,
            pause_play_key_mod: HotkeyModifiers(999_999),
            ..Settings::default()
        };
        let written = CompiledExeSettings::from(&garbage);
        assert_eq!(written.abort_play_key, 0);
        assert_eq!(written.pause_play_key_mod.0, 999_999 & 0xF);
        assert!(written.trailer_line().starts_with("abortkey=0;"));
    }

    #[test]
    fn trailer_win_key_vks_drop_to_unbound_like_settings_load() {
        // A hand-edited `abortkey=91`/`pausekey=92` (LWin/RWin)
        // armed the Win key itself in the runner, while the same
        // stored VKs heal to unbound in Settings/launcher: no
        // capture control can produce them (a bare Win press is
        // the Win modifier) and they render as "None" there, so
        // the binding was invisible. Every trailer entry point —
        // parse, apply (the runner path) and the writer-side
        // conversion/line — drops 91/92 to unbound, modifiers
        // staying as in the settings store; representable VKs
        // (incl. the Apps/Menu key 93) pass through per-field.
        let line = "abortkey=91;abortkeymod=2;pausekey=92;pausekeymod=1";
        let parsed = parse_compiled_exe_trailer(line).unwrap();
        assert_eq!(parsed.abort_play_key, 0);
        assert_eq!(parsed.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(parsed.pause_play_key, 0);
        assert_eq!(parsed.pause_play_key_mod, HotkeyModifiers::ALT);

        let mut settings = Settings::default();
        apply_compiled_exe_trailer(&mut settings, line);
        assert_eq!(settings.abort_play_key, 0);
        assert_eq!(settings.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(settings.pause_play_key, 0);
        assert_eq!(settings.pause_play_key_mod, HotkeyModifiers::ALT);

        let win = Settings {
            abort_play_key: 92,
            pause_play_key: 91,
            ..Settings::default()
        };
        let written = CompiledExeSettings::from(&win);
        assert_eq!(written.abort_play_key, 0);
        assert_eq!(written.pause_play_key, 0);
        let direct = CompiledExeSettings {
            abort_play_key: 91,
            pause_play_key: 92,
            ..CompiledExeSettings::default()
        };
        assert!(direct.trailer_line().starts_with("abortkey=0;abortkeymod="));
        assert!(direct.trailer_line().contains(";pausekey=0;"));

        let ok =
            parse_compiled_exe_trailer("abortkey=93;abortkeymod=8;pausekey=19;pausekeymod=0")
                .unwrap();
        assert_eq!(ok.abort_play_key, 93);
        assert_eq!(ok.pause_play_key, 19);
    }
}
