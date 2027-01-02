//! `.mcr` line parsers — one [`CommandParser`] per command family covering
//! every command type in the corpus (`tests/fixtures/mcr/MANIFEST.md`).
//! `mcr` owns all line-level quirks; these impls declare the keywords they
//! match and build the concrete commands, mirroring the specified
//! `CreateFromCommandString` `switch` arms.
//!
//! Registration: [`register_all`] is idempotent and is called automatically
//! by `mcr::parse_commands`/`parse_multiline` (and by
//! `lib.rs::register_command_parsers`).

use crate::command::{parse_integer, SharedCommand};
use crate::commands::flow::{
    BreakpointCommand, CommentCommand, ElseCommand, EndIfCommand, EndRepeatCommand,
    ExitLoopCommand, GotoCommand, LabelCommand, PausePlaybackCommand, PlayMacroCommand,
};
use crate::commands::input::{
    ClearClipboardCommand, DelayCommand, IncrementClipboardCommand, KeyboardCommand, MouseCommand,
    PasteCommand, SetClipboardCommand, TypeDateCommand, TypeEnvironmentCommand, TypeTextCommand,
};
use crate::commands::misc::{
    self, caption_and_regex_flag, colon_flag_value, escaped_text_field, field, flag_field,
    flag_value, parse_color, parse_describe_hex_color, parse_int, parse_int64_saturating,
    without_trailing_blank_columns,
};
use crate::commands_if::{
    IfClipboardCommand, IfCurIterCommand, IfFileExistsCommand, IfImageCommand, IfMessageCommand,
    IfPixelColorCommand, IfPixelFoundCommand, IfProcessExistsCommand, IfWindowExistsCommand,
    IfWindowInFocusCommand,
};
use crate::commands_wait::{
    RepeatCommand, WaitForCursorCommand, WaitForProcessCommand, WaitForUserCommand,
    WaitForWindowCommand,
};
use crate::mcr::{self, CommandParser, MatchedLine};
use crate::primitives::{
    culture_starts_with, is_unbound_key_name, keycode_escape_tail, vk_by_key_name,
    ClipboardCompareType, CoordinatesMode, HotkeyModifiers, KeyboardEventType, MouseEventCodes,
    Rect,
};

/// Shared `fields[0]`-dispatch prelude: every parser here only handles the
/// `MatchedLine::Fields` shape (bare/prefixed matches are claimed explicitly).
fn fields<'a>(matched: MatchedLine<'a>) -> Result<(&'a str, Vec<&'a str>), String> {
    match matched {
        MatchedLine::Fields { keyword, fields } => Ok((keyword, fields)),
        _ => Err("unexpected match shape".to_string()),
    }
}

/// Tail of a single-text-field line (`fields[1..]`) re-joined with the
/// `" : "` separator the line was split on, so authored text containing
/// the separator round-trips. Missing tail keeps the `array[1]` error;
/// the bare keyword alone is claimed by each parser's
/// `bare_keywords` instead (blank-detail displayed rows, see
/// `bare_name_describe_copy_of_blank_detail_commands_loads`), so a
/// separator with its payload missing (`GOTO :`) stays an error.
fn joined_tail(fields: &[&str]) -> Result<String, String> {
    field(fields, 1)?;
    Ok(fields[1..].join(" : "))
}

/// `KeyboardCommand.GetCodeByKey`: `key.IndexOf("KeyCode") > -1` →
/// `int.Parse(key.Substring(7))` — contains-check anywhere, unconditional
/// 7-char skip, `int.Parse` allows surrounding whitespace and throws on
/// malformed/overflow input. Otherwise the key-name table, unknown → 0.
/// Recognition goes through [`keycode_escape_tail`], the lookup's own
/// escape check, so the hand-authored spellings every other entry
/// point accepts (ASCII case, leading padding) load here too instead
/// of degrading to key 0 or aborting the file.
fn key_code_strict(key: &str) -> Result<i32, String> {
    if let Some(tail) = keycode_escape_tail(key) {
        return parse_integer(&tail)
            .map(|v| v as i32)
            .ok_or_else(|| format!("invalid key code `{key}`"));
    }
    // The shared name lookup also resolves the displayed/common
    // aliases (`PgUp`, `Backspace`, `Esc`, bare modifiers, …) the
    // edit dialog and `--abortkey` accept, so a hand-authored line
    // using one loads as the intended key instead of key 0 and
    // re-saves in the canonical spelling. Genuinely unknown names
    // keep 0, as the fixture corpus pins.
    Ok(vk_by_key_name(key))
}

/// The appear/disappear mode word, ASCII-case-insensitively with
/// padding trimmed — the hand-authored-line tolerance the mouse
/// and keyboard event parsers apply, so `Appear` does not
/// silently flip to disappear (the unknown-mode fallback).
fn wait_mode_of(f: &str) -> Option<bool> {
    let f = f.trim();
    if f.eq_ignore_ascii_case("appear") {
        Some(true)
    } else if f.eq_ignore_ascii_case("disappear") {
        Some(false)
    } else {
        None
    }
}

/// The colon-merged mode spelling (`: appear`): a caption/name
/// ending in `" :"` merges its colon into the mode field when
/// the canonical tail is written.
fn wait_colon_mode_of(f: &str) -> Option<bool> {
    f.trim().strip_prefix(':').and_then(wait_mode_of)
}

fn wait_mode_like(f: &str) -> bool {
    wait_mode_of(f).is_some() || wait_colon_mode_of(f).is_some()
}

/// How many of the positional canonical tail slots present
/// (mode field 2, ms field 3, regex flag field 4) do not hold
/// a canonical value. Extra fields past the flag are ignored
/// by the canonical parse, so they are not slots.
fn wait_tail_slots_invalid(fields: &[&str]) -> usize {
    let mut invalid = usize::from(!wait_mode_like(fields[2]));
    if fields.len() > 3 {
        invalid += usize::from(parse_int64_saturating(fields[3]).is_err());
    }
    if fields.len() > 4 {
        invalid += usize::from(flag_value(fields[4]).is_none());
    }
    invalid
}

/// Whether the last three fields form the canonical tail the
/// overlapping-separator anchoring in [`wait_tail`] reads.
fn wait_anchored_tail_valid(fields: &[&str]) -> bool {
    fields.len() > 5
        && !wait_mode_like(fields[2])
        && wait_mode_like(fields[fields.len() - 3])
        && parse_int64_saturating(fields[fields.len() - 2]).is_ok()
        && flag_value(fields[fields.len() - 1]).is_some()
}

/// The displayed `WAIT FOR PROCESS` columns copied into a
/// `.mcr` when the process name itself contains `" : "`: the
/// name alone is shown, so the copy splits into extra fields
/// and the positional tail read a name segment as the mode —
/// unknown modes fall back to disappear, silently flipping an
/// appear wait against a truncated name. Re-join the whole
/// tail as the name (unshown tail at its defaults) only when
/// it is not a canonical tail: at least two tail slots hold
/// non-canonical values (the sole slot of a three-field line
/// counts), and no anchored overlapping-separator tail is
/// present. A canonical-shaped tail — including the
/// fixture-pinned unknown mode with a well-formed ms/flag
/// tail, and a tail with a single garbage slot — keeps its
/// existing reading, so no loadable canonical line is
/// re-read. A mode word in the mode slot likewise keeps the
/// canonical reading however blank or garbage the timeout/
/// flag slots after it are: those slots read at their
/// defaults in the guarded tail, while re-joining them into
/// the name flipped a disappear wait to appear against a
/// name carrying the whole tail.
fn wait_process_describe_copy(fields: &[&str]) -> Option<String> {
    if fields.len() < 3 || wait_mode_like(fields[2]) {
        return None;
    }
    let invalid = wait_tail_slots_invalid(fields);
    ((invalid >= 2 || fields.len() == 3 && invalid == 1) && !wait_anchored_tail_valid(fields))
        .then(|| mcr::unescape_title(&fields[1..].join(" : ")))
}

/// The displayed `WAIT FOR WINDOW` columns (caption plus the
/// mode) copied into a `.mcr` when the caption itself
/// contains `" : "`, flipping/truncating the same way as
/// [`wait_process_describe_copy`]. The copy ends in the mode
/// word; re-join the caption before it only when at least two
/// positional tail slots are non-canonical, so a canonical or
/// single-garbage-slot tail keeps its existing reading.
fn wait_window_describe_copy(fields: &[&str]) -> Option<(String, bool)> {
    if fields.len() < 4 || wait_tail_slots_invalid(fields) < 2 {
        return None;
    }
    let last = fields[fields.len() - 1];
    let (exists, colon) = match wait_mode_of(last) {
        Some(exists) => (exists, false),
        None => (wait_colon_mode_of(last)?, true),
    };
    let mut written = fields[1..fields.len() - 1].join(" : ");
    if colon {
        written.push_str(" :");
    }
    Some((mcr::unescape_title(&written), exists))
}

/// `WAIT FOR`/`WAIT FOR PROCESS` caption (field 1) + shared tail:
/// `<appear|disappear> : <ms> : <regex>`.
///
/// The appear/disappear field is read unguarded, then the ms and regex
/// fields are read sequentially inside one guarded step: a malformed ms
/// leaves the defaults (ms=0, regex=false) and still returns the
/// command, while a good ms survives a missing regex field. The
/// timeout is stored as `i64`, so it is parsed with the saturating
/// grammar the other `i64` fields use: a finite value past `i32`
/// stays finite (and keeps its regex flag) instead of flipping to
/// the wait-forever 0, and a magnitude past `i64` saturates.
fn wait_tail(fields: &[&str], start: usize) -> Result<(String, bool, i64, bool), String> {
    // Sacrificial form: a caption/name ending in `" :"` at the
    // default tail (appear, timeout 0, regex off) loads from a
    // line ending in the `" :"` the loader strips
    // (`WAIT FOR : Notepad : :`), like every sibling caption
    // command. The strip leaves exactly the keyword and the
    // caption field; a merely truncated line (`WAIT FOR :
    // Notepad`) has no trailing colon and stays a parse error
    // below instead of becoming a silent appear-forever wait.
    if fields.len() == start && fields[start - 1].ends_with(" :") {
        return Ok((mcr::unescape_title(fields[start - 1]), true, 0, false));
    }
    // A caption/name containing the overlapping separator
    // `" : : "` (`a : : b`) survives the writer's escape with a
    // raw `" : "` still inside it (`a :: : b`), so the written
    // line splits into extra fields and the positional mode
    // field holds a caption segment. Past the canonical length,
    // when that field is not a mode and the LAST three fields
    // form a canonical tail, anchor the tail there and re-join
    // the caption between — like the caption commands'
    // `caption_and_tail_start` — instead of truncating the
    // caption and flipping appear to disappear. Extra trailing
    // fields after a positional canonical tail stay ignored.
    let mode_of = wait_mode_of;
    let colon_mode_of = wait_colon_mode_of;
    let mode_like = wait_mode_like;
    let anchored = if fields.len() > start + 3
        && !mode_like(fields[start])
        && mode_like(fields[fields.len() - 3])
        && parse_int64_saturating(fields[fields.len() - 2]).is_ok()
        && flag_value(fields[fields.len() - 1]).is_some()
    {
        Some(fields.len() - 3)
    } else {
        None
    };
    let start = anchored.unwrap_or(start);
    // A caption/name ending in `" :"` with a non-default tail has
    // no sacrificial form: the writer's canonical tail merges the
    // trailing colon into the mode field (`WAIT FOR : Notepad : :
    // appear : 5000 : 0` splits to caption `Notepad`, mode
    // `: appear`). Return the colon to the caption and read the
    // mode after it — otherwise the caption loses its colon and
    // an appear wait flips to disappear on reload.
    let written_caption = if anchored.is_some() {
        fields[1..start].join(" : ")
    } else {
        field(fields, 1)?.to_string()
    };
    let mode_field = field(fields, start)?;
    let (caption, exists) = match colon_mode_of(mode_field) {
        Some(exists) => (
            format!("{} :", mcr::unescape_title(&written_caption)),
            exists,
        ),
        // Outside the specified try: a missing field here is a real
        // parse error. An unknown mode keeps the disappear fallback.
        None => (
            mcr::unescape_title(&written_caption),
            mode_of(mode_field).unwrap_or(false),
        ),
    };
    let mut ms = 0i64;
    let mut regex = false;
    // Inside the guarded step: first the ms field must index and
    // parse. The abs saturates, so the most negative magnitude is
    // the largest finite timeout, never an overflow.
    if let Ok(raw) = field(fields, start + 1) {
        if let Ok(v) = parse_int64_saturating(raw) {
            ms = v.saturating_abs();
            // The regex field is only reached when the ms assignment
            // succeeded; a missing/bad index leaves regex=false but
            // keeps the parsed ms (sequential semantics).
            if let Ok(f) = field(fields, start + 2) {
                regex = flag_value(f).unwrap_or(false);
            }
        }
    }
    Ok((caption, exists, ms, regex))
}

// ---------------------------------------------------------------------------
// Flow / structural commands (commands::flow)
// ---------------------------------------------------------------------------

/// Bare `BREAKPOINT`/`ENDIF`/`ELSE`/`ENDREPEAT`/`EXIT LOOP`/`PAUSE PLAYBACK`,
/// `LABEL`/`COMMENT` prefixes, `GOTO`/`PLAY MACRO` fields.
pub struct FlowParser;

impl CommandParser for FlowParser {
    fn bare_keywords(&self) -> &'static [&'static str] {
        &[
            "BREAKPOINT",
            "ENDIF",
            // Displayed name of `ENDIF` in the command list.
            "END IF",
            "ELSE",
            "ENDREPEAT",
            // Displayed name of `ENDREPEAT` in the command list
            // and insert menu.
            "END REPEAT",
            "EXIT LOOP",
            "PAUSE PLAYBACK",
            // Blank-detail displayed rows copied bare (see
            // `bare_name_describe_copy_of_blank_detail_commands_loads`):
            // an empty label/comment shows no detail text, so the
            // copy is the name alone and must not hit the prefix
            // `Substring` error.
            "LABEL",
            "COMMENT",
            "GOTO",
            "PLAY MACRO",
        ]
    }

    fn line_prefixes(&self) -> &'static [(&'static str, usize)] {
        // `StartsWith("LABEL")`/`Substring(8)`, `StartsWith("COMMENT")`/
        // `Substring(10)` — no separator required.
        &[("LABEL", 8), ("COMMENT", 10)]
    }

    fn field_keywords(&self) -> &'static [&'static str] {
        &["GOTO", "PLAY MACRO"]
    }

    fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String> {
        Ok(match matched {
            MatchedLine::Bare { keyword } => match keyword {
                "BREAKPOINT" => mcr::shared_command(BreakpointCommand),
                "ENDIF" | "END IF" => mcr::shared_command(EndIfCommand),
                "ELSE" => mcr::shared_command(ElseCommand),
                "ENDREPEAT" | "END REPEAT" => mcr::shared_command(EndRepeatCommand),
                "EXIT LOOP" => mcr::shared_command(ExitLoopCommand),
                "PAUSE PLAYBACK" => mcr::shared_command(PausePlaybackCommand),
                "LABEL" => mcr::shared_command(LabelCommand {
                    label_name: String::new(),
                }),
                "COMMENT" => mcr::shared_command(CommentCommand {
                    text: String::new(),
                }),
                "GOTO" => mcr::shared_command(GotoCommand {
                    label_name: String::new(),
                }),
                "PLAY MACRO" => mcr::shared_command(PlayMacroCommand {
                    filename: String::new(),
                }),
                _ => return Err(format!("no parser for bare `{keyword}`")),
            },
            MatchedLine::Prefixed { keyword, payload } => match keyword {
                "LABEL" => mcr::shared_command(LabelCommand {
                    label_name: payload,
                }),
                "COMMENT" => mcr::shared_command(CommentCommand { text: payload }),
                _ => return Err(format!("no parser for prefix `{keyword}`")),
            },
            MatchedLine::Fields { keyword, fields } => match keyword {
                // Single raw text field (LABEL keeps its full
                // payload too): re-join the tail so a label or
                // macro filename containing `" : "` is not
                // truncated at `fields[1]` on reload.
                "GOTO" => mcr::shared_command(GotoCommand {
                    label_name: joined_tail(&fields)?,
                }),
                "PLAY MACRO" => mcr::shared_command(PlayMacroCommand {
                    filename: joined_tail(&fields)?,
                }),
                _ => return Err(format!("no parser for `{keyword}`")),
            },
        })
    }

    fn play_macro_filename(&self, fields: &[&str]) -> Option<String> {
        if fields.first() == Some(&"PLAY MACRO") && fields.len() > 1 {
            // Same tail re-join as the PLAY MACRO build above, so
            // inlining names the same file the command carries.
            Some(fields[1..].join(" : "))
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Input / clipboard commands (commands::input)
// ---------------------------------------------------------------------------

/// Bare `PASTE`/`CLEAR CLIPBOARD`, field commands `DELAY`, `Mouse`,
/// `Keyboard`, `TYPE TEXT`, `TYPE DATE`, `TYPE ENVIRONMENT`,
/// `SET CLIPBOARD`, `INCREMENT CLIPBOARD`.
pub struct InputParser;

/// `s.Substring(1)` for the coordinate-prefix path: drops the first
/// UTF-16 code unit unconditionally; an empty string (or a string with
/// fewer than 1 unit — same thing) is the `ArgumentOutOfRange` throw
/// (a parse error here). Splitting a surrogate pair leaves a lone
/// surrogate in C#, U+FFFD here — both fail downstream `int.Parse`.
fn substring1(s: &str) -> Result<String, String> {
    mcr::substring_utf16(s, 1).ok_or_else(|| "Substring(1) out of range".to_string())
}

/// A hand-authored coordinate prefix: optional leading padding, then
/// one of `prefixes` in either ASCII case, returning the lowercased
/// prefix letter and the coordinate text after it. Only consulted
/// when the exact canonical spelling did not match, so canonical
/// lines keep their established reading byte-for-byte; a lowercase
/// or padded spelling (`r10`, ` R10`) previously aborted the whole
/// file load as a malformed integer, while every neighbouring field
/// (keyword, event name, flag, integer) already tolerates case and
/// padding variants of its canonical spelling.
fn hand_authored_coord_prefix<'a>(s: &'a str, prefixes: &[char]) -> Option<(char, &'a str)> {
    let mut chars = s.trim_start().chars();
    let first = chars.next()?;
    let lower = first.to_ascii_lowercase();
    (first.is_ascii_alphabetic() && prefixes.contains(&lower)).then(|| (lower, chars.as_str()))
}

/// The Y text beside a hand-authored X prefix: Y's own prefix letter
/// (either case, padded) is dropped when present, and a plain Y is
/// kept whole — the blind first-char drop belongs to the exact
/// canonical spelling only, so `r10 : 20` means Y=20, not Y=0.
fn hand_authored_coord_y<'a>(ys: &'a str, prefixes: &[char]) -> &'a str {
    match hand_authored_coord_prefix(ys, prefixes) {
        Some((_, rest)) => rest,
        None => ys,
    }
}

/// The `describe()` detail columns of a mouse command, as shown in
/// the command list: `<Event> : X = <x> : Y = <y>` (or `Rel X/Y`,
/// `Offset X/Y`), and `<Event> : Wheel: <delta>` for wheel events.
/// A hand-authored line copying those columns used to abort the
/// whole load (`int.Parse` on the event name, after the blind
/// `C`-prefix drop turned `Click` into `lick`). An undefined
/// event code displays as its decimal number, so its copied
/// columns put that number in the X slot (`523 : X = 10 : Y =
/// 20`) and aborted on the `X =` column read as Y. No canonical
/// line can match either shape: its Y field is numeric or
/// `R`/`C`-prefixed numeric, never an `X =` column. Returns
/// `None` for anything else, leaving the canonical parse (and
/// its errors) exactly as before.
fn parse_mouse_describe_columns(fields: &[&str]) -> Option<Result<MouseCommand, String>> {
    const EVENTS: [&str; 11] = [
        "LeftButtonDown",
        "LeftButtonUp",
        "Move",
        "Wheel",
        "HorizontalWheel",
        "RightButtonDown",
        "RightButtonUp",
        "MiddleButtonDown",
        "MiddleButtonUp",
        "Click",
        "RightClick",
    ];
    let event_name = fields.get(1)?.trim();
    if !EVENTS.iter().any(|e| event_name.eq_ignore_ascii_case(e)) && parse_int(event_name).is_err()
    {
        return None;
    }
    let detail = fields.get(2)?.trim();
    // One detail column: `<label> = <int>` for coordinates,
    // `<Event>: <int>` for the wheel delta.
    fn column<'a>(text: &'a str, labels: &[&str]) -> Option<(usize, &'a str)> {
        for (i, label) in labels.iter().enumerate() {
            if text
                .get(..label.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(label))
            {
                if let Some(value) = text[label.len()..].trim_start().strip_prefix('=') {
                    return Some((i, value.trim()));
                }
            }
        }
        None
    }
    let event = MouseEventCodes::from_event_name(event_name).ok()?;
    if matches!(
        event,
        MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel
    ) {
        let (name, delta) = detail.split_once(':')?;
        if !name.trim().eq_ignore_ascii_case(event_name) {
            return None;
        }
        return Some(parse_int(delta.trim()).map(|wheel_delta| MouseCommand {
            mouse_x: 0,
            mouse_y: 0,
            mouse_event_code: event,
            wheel_delta,
            use_current_position_ignore_xy: false,
            coordinates_mode: CoordinatesMode::Absolute,
            randomize_coordinates_by: 0,
        }));
    }
    let (mode, x) = column(detail, &["X", "Rel X", "Offset X"])?;
    let (y_mode, y) = column(fields.get(3)?.trim(), &["Y", "Rel Y", "Offset Y"])?;
    if mode != y_mode {
        return None;
    }
    Some((|| {
        Ok(MouseCommand {
            mouse_x: parse_int(x)?,
            mouse_y: parse_int(y)?,
            mouse_event_code: event,
            wheel_delta: 0,
            use_current_position_ignore_xy: false,
            coordinates_mode: match mode {
                1 => CoordinatesMode::RelativeToForegroundWnd,
                2 => CoordinatesMode::RelativeToCurrentMousePosition,
                _ => CoordinatesMode::Absolute,
            },
            randomize_coordinates_by: 0,
        })
    })())
}

/// `Mouse : X : Y : Event : WheelDelta : useCurXY : randCoords`.
///
/// C# (`MacroCommand.CreateFromCommandString`, reference
/// the specification): the `R`/`C`
/// prefix is read from **X only** — `CoordinatesMode` is set and BOTH
/// `xs`/`ys` lose their first char blindly (`ys.Substring(1)` runs even
/// when Y carries no prefix, so `Mouse : R10 : 20 : ...` parses Y as `0`
/// and `Mouse : 10 : R20 : ...` is an `int.Parse` error). `WheelDelta` is
/// read (`int.Parse(array[4])`) for `Wheel` (required) and
/// `HorizontalWheel` (kept when present, 0 when the field is absent so
/// older short lines still load). Every other event keeps a valid
/// `array[4]` value as a dormant delta — the edit dialog preserves it
/// when the event is switched away from a wheel event and `to_line`
/// always writes it, so dropping it here silently reset it on
/// save/reload — while a malformed or out-of-range dormant field
/// still loads as 0, as it did when the field was ignored entirely.
/// `useCurXY`/`randCoords` keep the `array.Length > n` guards.
fn parse_mouse(fields: &[&str]) -> Result<MouseCommand, String> {
    if let Some(describe) = parse_mouse_describe_columns(fields) {
        return describe;
    }
    let xs = field(fields, 1)?;
    let ys = field(fields, 2)?;
    // `xs.StartsWith("R")`/`("C")` is culture-sensitive (CurrentCulture):
    // leading collation-ignorable chars are skipped (`\u{AD}R10` matches
    // `R`), then BOTH fields lose their first UTF-16 unit blindly via
    // `Substring(1)` — including the ignorable itself, which is why
    // `\u{AD}R10` then fails `int.Parse("R10")` exactly like C#.
    let (x_text, y_text, coordinates_mode) = if culture_starts_with(xs, "R") {
        (
            substring1(xs)?,
            substring1(ys)?,
            CoordinatesMode::RelativeToForegroundWnd,
        )
    } else if culture_starts_with(xs, "C") {
        (
            substring1(xs)?,
            substring1(ys)?,
            CoordinatesMode::RelativeToCurrentMousePosition,
        )
    } else if let Some((prefix, rest)) = hand_authored_coord_prefix(xs, &['r', 'c']) {
        (
            rest.to_string(),
            hand_authored_coord_y(ys, &['r', 'c']).to_string(),
            if prefix == 'r' {
                CoordinatesMode::RelativeToForegroundWnd
            } else {
                CoordinatesMode::RelativeToCurrentMousePosition
            },
        )
    } else {
        (xs.to_string(), ys.to_string(), CoordinatesMode::Absolute)
    };
    let event = MouseEventCodes::from_event_name(field(fields, 3)?)?;
    // Missing `array[4]` is a real error ONLY for Wheel;
    // HorizontalWheel keeps a present delta (recorded macros carry
    // one) and defaults to 0 without it. Other events keep a valid
    // present delta dormant (see the fn doc) and load a malformed
    // one as 0 instead of failing a file that used to load.
    let wheel_delta = match event {
        MouseEventCodes::Wheel => parse_int(field(fields, 4)?)?,
        MouseEventCodes::HorizontalWheel => match fields.get(4) {
            Some(text) => parse_int(text)?,
            None => 0,
        },
        _ => fields
            .get(4)
            .and_then(|text| parse_int(text).ok())
            .unwrap_or(0),
    };
    Ok(MouseCommand {
        mouse_x: parse_int(&x_text)?,
        mouse_y: parse_int(&y_text)?,
        mouse_event_code: event,
        wheel_delta,
        use_current_position_ignore_xy: flag_field(fields, 5),
        coordinates_mode,
        randomize_coordinates_by: if fields.len() > 6 {
            parse_int(field(fields, 6)?)?
        } else {
            0
        },
    })
}

impl CommandParser for InputParser {
    fn bare_keywords(&self) -> &'static [&'static str] {
        &[
            "PASTE",
            "CLEAR CLIPBOARD",
            // Blank-detail displayed rows copied bare.
            "TYPE TEXT",
            "TYPE DATE",
            "TYPE ENVIRONMENT",
            "SET CLIPBOARD",
        ]
    }

    fn field_keywords(&self) -> &'static [&'static str] {
        &[
            "DELAY",
            "Mouse",
            "Keyboard",
            "TYPE TEXT",
            "TYPE DATE",
            "TYPE ENVIRONMENT",
            "SET CLIPBOARD",
            "INCREMENT CLIPBOARD",
        ]
    }

    fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String> {
        Ok(match matched {
            MatchedLine::Bare { keyword } => match keyword {
                "PASTE" => mcr::shared_command(PasteCommand),
                "CLEAR CLIPBOARD" => mcr::shared_command(ClearClipboardCommand),
                "TYPE TEXT" => mcr::shared_command(TypeTextCommand {
                    text: String::new(),
                }),
                "TYPE DATE" => mcr::shared_command(TypeDateCommand {
                    format_string: String::new(),
                }),
                "TYPE ENVIRONMENT" => mcr::shared_command(TypeEnvironmentCommand {
                    var_name: String::new(),
                }),
                "SET CLIPBOARD" => mcr::shared_command(SetClipboardCommand::new("")),
                _ => return Err(format!("no parser for bare `{keyword}`")),
            },
            MatchedLine::Fields { keyword, fields } => match keyword {
                // `DELAY : <ms> [: <flag> : <randMs>]` — a third field
                // without the fourth is an `array[3]` error (C# always reads
                // it when present, regardless of the flag value). The
                // exception is the displayed row copied with its
                // trailing blank detail columns (`DELAY : 500 :  : `):
                // every field past the milliseconds is blank, so it
                // is the plain delay the list shows, not a randomize
                // flag with its amount missing.
                "DELAY" => {
                    let ms = parse_int(field(&fields, 1)?)?;
                    let (randomize, rand_ms) =
                        if fields.len() > 2 && fields[2..].iter().all(|f| f.trim().is_empty()) {
                            (false, 0)
                        } else if fields.len() > 2 {
                            (flag_field(&fields, 2), parse_int(field(&fields, 3)?)?)
                        } else {
                            (false, 0)
                        };
                    mcr::shared_command(DelayCommand {
                        pause_in_milliseconds: ms,
                        randomize,
                        randomize_milliseconds: rand_ms,
                    })
                }
                "Mouse" => mcr::shared_command(parse_mouse(&fields)?),
                "Keyboard" => {
                    // The command list shows the detail columns
                    // event-first with the key quoted (`KEYBOARD |
                    // KeyDown | "A"`), the reverse of the file
                    // line. Copying that form loaded silently as
                    // key 0 / KeyUp — a no-op — because `KeyDown`
                    // is no key name and `"A"` is no event name.
                    // No canonical line can match: its key field
                    // is never an event name with a quoted or
                    // known key after it.
                    let first = field(&fields, 1)?.trim();
                    let second = field(&fields, 2)?.trim();
                    let quoted_key = second.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
                    if ["KeyDown", "KeyUp", "KeyPress"]
                        .iter()
                        .any(|e| first.eq_ignore_ascii_case(e))
                        && (quoted_key.is_some() || vk_by_key_name(second) != 0)
                    {
                        mcr::shared_command(KeyboardCommand {
                            key_code: key_code_strict(quoted_key.unwrap_or(second))?,
                            key_event_type: KeyboardEventType::from_event_name(first),
                        })
                    } else {
                        mcr::shared_command(KeyboardCommand {
                            key_code: key_code_strict(field(&fields, 1)?)?,
                            key_event_type: KeyboardEventType::from_event_name(field(&fields, 2)?),
                        })
                    }
                }
                // `TYPE TEXT : <escaped>` is a single escaped
                // text field (see `escaped_text_field`): re-join
                // the tail so authored text containing the raw
                // `" : "` separator (hand-edited/pasted macro
                // text, where the escaped `" :: "` form was not
                // used) is typed in full instead of truncating
                // at `fields[1]`, minus a copied row's trailing
                // blank detail columns.
                "TYPE TEXT" => mcr::shared_command(TypeTextCommand {
                    text: escaped_text_field(&fields)?,
                }),
                // `TYPE DATE : <format>` / `TYPE ENVIRONMENT : <name>`
                // are single-text-field commands whose `to_line` emits
                // the text raw, so a format like `HH : mm` (or a Unix
                // env name containing the separator) split into extra
                // fields and everything past `fields[1]` was silently
                // dropped on reload. Re-join the tail: files without
                // the separator parse exactly as before, and authored
                // text now round-trips instead of truncating.
                "TYPE DATE" => mcr::shared_command(TypeDateCommand {
                    format_string: joined_tail(&fields)?,
                }),
                "TYPE ENVIRONMENT" => mcr::shared_command(TypeEnvironmentCommand {
                    var_name: joined_tail(&fields)?,
                }),
                // `SET CLIPBOARD : <text> : <promptFlag> : <promptText>` —
                // parse runs the FULL `Unescape` chain (`{#crlf#}` ->
                // CRLF, then ` :: ` -> ` : `) and `to_line` escapes
                // symmetrically, so separator text round-trips.
                "SET CLIPBOARD" => {
                    // The stored text is a middle field: a raw
                    // `" : "` inside it (hand-edited/pasted macro
                    // text, where the escaped `" :: "` form was
                    // not used) shifts the flag/prompt tail, and
                    // the writer's own line for a text ending in
                    // `" :"` with a non-default tail re-splits the
                    // same way. The flag field only ever holds
                    // `0`/`1`, so when the positional flag field
                    // is neither, the text ran past it: anchor to
                    // the first flag-like field after it (the
                    // prompt after that flag is the raw last
                    // field, re-joined) and re-join the text
                    // between, instead of truncating it. A text
                    // ending in `" :"` merges its colon into the
                    // flag field (`a : : 0 : note` splits to
                    // `a`, `: 0`, `note`), so a `: 0`/`: 1` field
                    // anchors too, with the colon returned to
                    // the text. With no flag-like field at all
                    // the whole tail is the text. Canonical
                    // lines (flag-like positional field, prompt
                    // separators included) parse exactly as
                    // before.
                    // A copied displayed row carries two
                    // trailing blank detail columns after the
                    // shown text; drop exactly those when no
                    // flag-like field remains after the text,
                    // instead of absorbing them into it. A
                    // canonical line's flag — and a prompt
                    // itself ending in blank columns behind
                    // that flag — keeps its existing reading.
                    let fields = {
                        let stripped = without_trailing_blank_columns(&fields, 2);
                        if stripped.len() < fields.len()
                            && stripped[2..]
                                .iter()
                                .all(|f| flag_value(f).is_none() && colon_flag_value(f).is_none())
                        {
                            stripped
                        } else {
                            &fields[..]
                        }
                    };
                    let flag_like = |f: &str| flag_value(f).is_some();
                    let colon_flag = colon_flag_value;
                    let (text, flag, prompt) = if fields.len() > 2 && !flag_like(fields[2]) {
                        match (2..fields.len()).find(|&i| {
                            colon_flag(fields[i]).is_some() || (i > 2 && flag_like(fields[i]))
                        }) {
                            Some(i) => {
                                let colon = colon_flag(fields[i]);
                                let mut text = fields[1..i].join(" : ");
                                if colon.is_some() {
                                    text.push_str(" :");
                                }
                                (
                                    text,
                                    colon.or_else(|| flag_value(fields[i])).unwrap_or(false),
                                    (i + 1 < fields.len()).then(|| fields[i + 1..].join(" : ")),
                                )
                            }
                            None => (fields[1..].join(" : "), false, None),
                        }
                    } else {
                        (
                            field(fields, 1)?.to_string(),
                            flag_field(fields, 2),
                            // The prompt text is the last field and
                            // is emitted raw, so re-join its tail:
                            // a prompt containing `" : "` was
                            // silently cut at the first separator
                            // on load.
                            (fields.len() > 3).then(|| fields[3..].join(" : ")),
                        )
                    };
                    let mut c = SetClipboardCommand::new(crate::unescape_text(&text));
                    c.set_prompt_for_value(flag);
                    if let Some(prompt) = prompt {
                        c.prompt_text = prompt;
                    }
                    mcr::shared_command(c)
                }
                "INCREMENT CLIPBOARD" => mcr::shared_command(IncrementClipboardCommand {
                    value: parse_int(field(&fields, 1)?)?,
                }),
                _ => return Err(format!("no parser for `{keyword}`")),
            },
            _ => return Err("unexpected match shape".to_string()),
        })
    }
}

// ---------------------------------------------------------------------------
// REPEAT + WAIT family (commands_wait)
// ---------------------------------------------------------------------------

/// The canonical WAIT FOR USER key field: the stored VK number,
/// or the key name every surface shows (`Q`, `F9`, `PageUp`,
/// `none`, `KeyCode65`) — the same name grammar the settings
/// store accepts for its `*Key` fields. The number is tried
/// first, so a numeric field keeps its exact reading (`5` is
/// VK 5, not the D5 digit key the name lookup would give).
/// `None` for an unknown name, which keeps the caller's
/// existing error / both-defaults behaviour.
fn wait_for_user_key(field: &str) -> Option<i32> {
    parse_int(field)
        .ok()
        .or_else(|| crate::settings_store::hotkey_key_from_name(field))
}

/// The canonical WAIT FOR USER modifiers field: the stored
/// bitmask, or the modifier names the chord label shows
/// (`Ctrl`, `Shift+Ctrl`, `none`) — the shared settings/compile
/// grammar, so an unknown or contradictory name (`Ctrl+Banana`,
/// `None+Ctrl`) is `None` rather than a partial chord. The
/// number is tried first, stray bits included, as before.
fn wait_for_user_modifiers(field: &str) -> Option<i32> {
    parse_int(field)
        .ok()
        .or_else(|| crate::settings_store::hotkey_modifiers_from_name(field))
}

/// The `describe()` detail columns of a WAIT FOR USER command, as
/// shown in the command list: `<chord> : <ms>`, where the chord is
/// `any` or a `Shift+Ctrl+Alt+Windows+<key>` spelling. A
/// hand-authored line copying those columns used to abort the
/// whole load (`int.Parse` on the chord). No canonical line can
/// match: its key field is numeric, so a numeric first field
/// (including a truncated canonical line, whose second field is
/// the modifier mask) is left to the canonical parse, as is any
/// unknown chord — both keep their existing errors. A recognised
/// chord with a malformed timeout is still a parse error. A
/// resume key with no `Keys` member name displays as the
/// modifier prefix alone (`Ctrl+Alt+`, blank with no
/// modifiers): that trailing empty part loads as the unbound
/// key 0, like the displayed `None`, keeping the modifiers.
fn parse_wait_for_user_describe_columns(
    fields: &[&str],
) -> Option<Result<WaitForUserCommand, String>> {
    if fields.len() != 3 && !(fields.len() == 4 && fields[3].trim().is_empty()) {
        return None;
    }
    let chord = fields[1].trim();
    if parse_int(chord).is_ok() {
        return None;
    }
    // A modifier-name second field is a truncated canonical
    // line (`WAIT FOR USER : Q : Ctrl`, timeout missing), not
    // describe columns with a garbage timeout: the describe
    // timeout is numeric, so leave it to the canonical parse
    // like its numeric twin (`120 : 4`).
    if parse_int(fields[2]).is_err()
        && crate::settings_store::hotkey_modifiers_from_name(fields[2]).is_some()
    {
        return None;
    }
    let mut c = WaitForUserCommand::new();
    if chord.eq_ignore_ascii_case("any") {
        c.wait_for_anything = true;
    } else if chord.is_empty() {
        // Unnamed key, no modifiers: the chord column is blank.
        c.wait_for_anything = false;
        c.key = 0;
        c.modifiers = HotkeyModifiers::NONE;
    } else {
        let parts: Vec<&str> = chord.split('+').map(str::trim).collect();
        // Only the final part may be empty (the unnamed key
        // behind its modifier prefix); an empty part anywhere
        // else is not a displayed chord.
        if parts[..parts.len() - 1].iter().any(|p| p.is_empty()) {
            return None;
        }
        let mut modifiers = HotkeyModifiers::NONE;
        for part in &parts[..parts.len() - 1] {
            modifiers = modifiers
                | if part.eq_ignore_ascii_case("shift") {
                    HotkeyModifiers::SHIFT
                } else if part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control")
                {
                    HotkeyModifiers::CONTROL
                } else if part.eq_ignore_ascii_case("alt") {
                    HotkeyModifiers::ALT
                } else if part.eq_ignore_ascii_case("windows") || part.eq_ignore_ascii_case("win") {
                    HotkeyModifiers::WIN
                } else {
                    return None;
                };
        }
        let key_name = parts[parts.len() - 1];
        // An empty final part is the unnamed key (above); it
        // loads as the unbound key 0. A lone modifier word with
        // no trailing `+` is not that display and keeps its
        // existing reading through the name lookup.
        let key = if key_name.is_empty() && parts.len() > 1 || is_unbound_key_name(key_name) {
            0
        } else {
            vk_by_key_name(key_name)
        };
        if key == 0 && !key_name.is_empty() && !is_unbound_key_name(key_name) {
            return None;
        }
        c.wait_for_anything = false;
        c.key = key;
        c.modifiers = modifiers;
    }
    Some(
        parse_int64_saturating(fields[2])
            .map(|ms| c.pause_in_milliseconds = ms.saturating_abs())
            .map(|()| c),
    )
}

/// Bare `WAIT FOR CURSOR`; fields `REPEAT`, `WAIT FOR USER`, `WAIT FOR`,
/// `WAIT FOR PROCESS`.
pub struct WaitParser;

impl CommandParser for WaitParser {
    fn bare_keywords(&self) -> &'static [&'static str] {
        // WAIT FOR PROCESS: blank-detail displayed row copied bare.
        &["WAIT FOR CURSOR", "WAIT FOR PROCESS"]
    }

    fn field_keywords(&self) -> &'static [&'static str] {
        &[
            "REPEAT",
            "WAIT FOR USER",
            "WAIT FOR",
            // Displayed name of `WAIT FOR` in the command list
            // and insert menu.
            "WAIT FOR WINDOW",
            "WAIT FOR PROCESS",
        ]
    }

    fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String> {
        Ok(match matched {
            MatchedLine::Bare { keyword } => match keyword {
                "WAIT FOR CURSOR" => mcr::shared_command(WaitForCursorCommand::new()),
                "WAIT FOR PROCESS" => mcr::shared_command(WaitForProcessCommand {
                    process_name: String::new(),
                    exists: true,
                    pause_in_milliseconds: 0,
                    treat_as_regex: false,
                }),
                _ => return Err(format!("no parser for bare `{keyword}`")),
            },
            MatchedLine::Fields { keyword, fields } => match keyword {
                // `REPEAT : <count> : <prompt> : <clipboard> : <promptText>
                //  : <random> : <upper>` — flags go through the specified setters
                // (each zeroes RepeatCount); prompt text is stored raw.
                "REPEAT" => {
                    let mut c = RepeatCommand::new();
                    c.repeat_count = parse_int64_saturating(field(&fields, 1)?)?;
                    if let Some(f) = fields.get(2) {
                        c.set_prompt_number_repeats(flag_value(f).unwrap_or(false));
                    }
                    if let Some(f) = fields.get(3) {
                        c.set_clipboard_number_repeats(flag_value(f).unwrap_or(false));
                    }
                    // Prompt text is emitted raw, so a separator
                    // inside it yields extra fields: past the
                    // canonical 7, anchor the random flag/upper
                    // limit to the LAST two fields and re-join the
                    // prompt between them, instead of shifting
                    // both into the wrong fields. But extra
                    // TRAILING fields after a complete canonical
                    // tail are ignored like everywhere else in the
                    // format (`... : 0 : 0 : extra1 : extra2`, or a
                    // huge trailing number), so only anchor when
                    // the last two fields actually look like the
                    // flag/upper pair AND the positional tail does
                    // not already form that pair on its own. The
                    // remaining ambiguity (a prompt whose last
                    // segment plus the real flag mimic a canonical
                    // tail) resolves positionally, as it did
                    // before prompt re-joining existed.
                    //
                    // A prompt ending in `" :"` with a non-default
                    // tail has no sacrificial form: the writer's
                    // canonical tail merges the trailing colon into
                    // the flag field (`... : prompt : : 1 : 5`
                    // splits to `prompt`, `: 1`, `5`). A `: 0`/`: 1`
                    // flag field therefore anchors too, with the
                    // colon returned to the prompt and the flag
                    // read after it — like the caption/OPEN FILE
                    // colon-flag anchoring — instead of losing the
                    // colon and flipping random repeats off (with
                    // an interior separator the merged field landed
                    // in the upper-limit position and aborted the
                    // whole load). The positional colon-flag pair
                    // is only read when no anchored tail claims the
                    // line, so a prompt whose own segments spell
                    // `: 1 : 5` before the real tail still re-joins
                    // whole; extra trailing fields after either
                    // tail stay ignored.
                    let flag_like = |f: &str| flag_value(f).is_some();
                    let colon_flag = colon_flag_value;
                    let anchored = fields.len() > 7
                        && (flag_like(fields[fields.len() - 2])
                            || colon_flag(fields[fields.len() - 2]).is_some())
                        && parse_int64_saturating(fields[fields.len() - 1]).is_ok()
                        && !(flag_like(fields[5]) && parse_int64_saturating(fields[6]).is_ok());
                    let positional_colon = !anchored
                        && fields.len() > 6
                        && colon_flag(fields[5]).is_some()
                        && parse_int64_saturating(fields[6]).is_ok();
                    if anchored {
                        c.prompt_text = fields[4..fields.len() - 2].join(" : ");
                        if colon_flag(fields[fields.len() - 2]).is_some() {
                            c.prompt_text.push_str(" :");
                        }
                    } else if let Some(t) = fields.get(4) {
                        c.prompt_text = if positional_colon {
                            format!("{t} :")
                        } else {
                            t.to_string()
                        };
                    }
                    // `array.Length > 6` guards BOTH random fields — a
                    // 6-field `REPEAT : 5 : 0 : 0 : p : 1` leaves
                    // RandomNumberRepeats=false.
                    if fields.len() > 6 {
                        let (random, upper) = if anchored {
                            (
                                colon_flag(fields[fields.len() - 2])
                                    .or_else(|| flag_value(fields[fields.len() - 2]))
                                    .unwrap_or(false),
                                fields[fields.len() - 1],
                            )
                        } else if positional_colon {
                            (colon_flag(fields[5]).unwrap(), fields[6])
                        } else {
                            (
                                flag_value(field(&fields, 5)?).unwrap_or(false),
                                field(&fields, 6)?,
                            )
                        };
                        c.set_random_number_repeats(random);
                        c.random_repeats_upper_limit = parse_int64_saturating(upper)?;
                    }
                    mcr::shared_command(c)
                }
                // `WAIT FOR USER : <key> : <mods> : <anything> : <ms>` —
                // `Modifiers` stores the raw int and the timeout is
                // abs'd at parse time. Like the window/process tail
                // it is `i64`-stored, so a finite value past `i32`
                // is kept (saturating past `i64`) instead of
                // aborting the whole load; a malformed spelling is
                // still a parse error.
                "WAIT FOR USER" => {
                    if let Some(describe) = parse_wait_for_user_describe_columns(&fields) {
                        return Ok(mcr::shared_command(describe?));
                    }
                    let mut c = WaitForUserCommand::new();
                    if let Some(raw) = fields.get(4) {
                        c.pause_in_milliseconds = parse_int64_saturating(raw)?.saturating_abs();
                    }
                    if flag_field(&fields, 3) {
                        c.wait_for_anything = true;
                        // The dormant resume chord is stored state:
                        // switching to wait-for-any-input keeps it in
                        // the command (the edit-dialog apply guard)
                        // and `to_line` writes it, so a numeric
                        // key/modifier pair must reload as written —
                        // discarding it reset the chord to the
                        // X + Alt+Ctrl default, and switching back
                        // to hotkey mode after reopening the macro
                        // silently resumed on that default. Garbage
                        // or missing fields keep BOTH defaults (the
                        // hand-edited-line leniency), never a mix.
                        if let (Some(key), Some(mods)) = (
                            fields.get(1).and_then(|f| wait_for_user_key(f)),
                            fields.get(2).and_then(|f| wait_for_user_modifiers(f)),
                        ) {
                            c.key = key;
                            c.modifiers = HotkeyModifiers(mods);
                        }
                    } else {
                        c.wait_for_anything = false;
                        // Either half may carry its displayed name
                        // instead of the stored number (see
                        // `wait_for_user_key`); an unknown name
                        // keeps the numeric field's parse error.
                        let key_field = field(&fields, 1)?;
                        c.key = wait_for_user_key(key_field)
                            .ok_or_else(|| format!("int.Parse(`{key_field}`)"))?;
                        let mods_field = field(&fields, 2)?;
                        c.modifiers = HotkeyModifiers(
                            wait_for_user_modifiers(mods_field)
                                .ok_or_else(|| format!("int.Parse(`{mods_field}`)"))?,
                        );
                    }
                    mcr::shared_command(c)
                }
                "WAIT FOR" | "WAIT FOR WINDOW" => {
                    // The displayed row shows caption and mode,
                    // so a copy carries one trailing blank
                    // detail column where the canonical line
                    // carries the timeout/flag tail; drop
                    // exactly that blank (a blank tail field
                    // reads at its default either way) so a
                    // separator-bearing caption still reaches
                    // the displayed-copy reading below.
                    let fields = without_trailing_blank_columns(&fields, 1);
                    // Displayed caption+mode copy with a
                    // separator in the caption (see
                    // `wait_window_describe_copy`).
                    if let Some((window_caption, exists)) = wait_window_describe_copy(fields) {
                        return Ok(mcr::shared_command(WaitForWindowCommand {
                            window_caption,
                            exists,
                            pause_in_milliseconds: 0,
                            treat_as_regex: false,
                        }));
                    }
                    let (window_caption, exists, ms, regex) = wait_tail(fields, 2)?;
                    mcr::shared_command(WaitForWindowCommand {
                        window_caption,
                        exists,
                        pause_in_milliseconds: ms,
                        treat_as_regex: regex,
                    })
                }
                "WAIT FOR PROCESS" => {
                    // A copied displayed row carries two
                    // trailing blank detail columns after the
                    // shown name; drop exactly those unless the
                    // field after the name is a mode word — a
                    // canonical tail (a disappear wait with a
                    // blank timeout/flag included) keeps its
                    // existing reading.
                    let fields = {
                        let stripped = without_trailing_blank_columns(&fields, 2);
                        if stripped.len() < fields.len()
                            && fields.get(2).is_none_or(|f| !wait_mode_like(f))
                        {
                            stripped
                        } else {
                            &fields[..]
                        }
                    };
                    // The displayed detail column is the process
                    // name alone (`WAIT FOR PROCESS | notepad`);
                    // copied into a `.mcr` it aborted on the
                    // missing mode field. Unlike WAIT FOR
                    // WINDOW — whose displayed columns include
                    // the mode, so its name-only shape stays a
                    // truncated-line error — name-only here is
                    // the displayed form, loading with the
                    // unshown tail at its defaults (appear, no
                    // timeout, literal name). A name carrying a
                    // colon is not taken: it may be a bare-colon
                    // canonical tail (`notepad:appear:100:0`)
                    // for the flexible-separator rescue, or the
                    // sacrificial trailing-colon form, both of
                    // which keep their existing reading.
                    if fields.len() == 2 && !fields[1].contains(':') {
                        return Ok(mcr::shared_command(WaitForProcessCommand {
                            process_name: mcr::unescape_title(fields[1]),
                            exists: true,
                            pause_in_milliseconds: 0,
                            treat_as_regex: false,
                        }));
                    }
                    // The same displayed name carrying `" : "`
                    // itself (see `wait_process_describe_copy`).
                    if let Some(process_name) = wait_process_describe_copy(fields) {
                        return Ok(mcr::shared_command(WaitForProcessCommand {
                            process_name,
                            exists: true,
                            pause_in_milliseconds: 0,
                            treat_as_regex: false,
                        }));
                    }
                    let (process_name, exists, ms, regex) = wait_tail(fields, 2)?;
                    mcr::shared_command(WaitForProcessCommand {
                        process_name,
                        exists,
                        pause_in_milliseconds: ms,
                        treat_as_regex: regex,
                    })
                }
                _ => return Err(format!("no parser for `{keyword}`")),
            },
            _ => return Err("unexpected match shape".to_string()),
        })
    }
}

// ---------------------------------------------------------------------------
// IF family (commands_if)
// ---------------------------------------------------------------------------

/// The ten `IF ...` field keywords.
pub struct IfParser;

/// `IF PIXEL COLOR EQUALS` coordinate pair with the specified X-prefix quirk.
/// C# checks `xs.StartsWith("R")`
/// ONLY: `RelativeCoordinates` is set and BOTH `xs`/`ys` lose their first
/// char blindly (`ys.Substring(1)` runs even when Y carries no prefix, so
/// `IF PIXEL COLOR EQUALS : R10 : 20 : ...` parses Y as `0` and
/// `... : 10 : R20 : ...` is an `int.Parse` error). There is no `C`
/// prefix here, unlike `Mouse`.
fn pixel_xy(fields: &[&str]) -> Result<(i32, i32, bool), String> {
    let xs = field(fields, 1)?;
    let ys = field(fields, 2)?;
    // `xs.StartsWith("R")` — culture-sensitive like `Mouse`'s prefix
    // (collation-ignorables skipped); `Substring(1)` drops the first
    // UTF-16 unit of BOTH fields blindly.
    if culture_starts_with(xs, "R") {
        Ok((
            parse_int(&substring1(xs)?)?,
            parse_int(&substring1(ys)?)?,
            true,
        ))
    } else if let Some((_, rest)) = hand_authored_coord_prefix(xs, &['r']) {
        // Hand-authored lowercase/padded spelling, like `Mouse`:
        // relative, with Y's own optional prefix dropped and a
        // plain Y kept whole. No `C` mode exists here, so a `c`
        // prefix still errors below.
        Ok((
            parse_int(rest)?,
            parse_int(hand_authored_coord_y(ys, &['r']))?,
            true,
        ))
    } else {
        Ok((parse_int(xs)?, parse_int(ys)?, false))
    }
}

/// `FIND PIXEL`/`IF PIXEL FOUND` rect: file order `T : L : B : R` ->
/// `Rect(left, top, right, bottom)`; read only when `fields.len() > 4`.
fn pixel_rect(fields: &[&str]) -> Result<Rect, String> {
    if fields.len() > 4 {
        Ok(Rect::new(
            parse_int(field(fields, 5)?)?,
            parse_int(field(fields, 4)?)?,
            parse_int(field(fields, 7)?)?,
            parse_int(field(fields, 6)?)?,
        ))
    } else {
        Ok(Rect::EMPTY)
    }
}

/// `L;T;W;H` semicolon region -> `Rect` edges (same as `FIND IMAGE`).
fn search_region(field_text: &str) -> Result<Option<Rect>, String> {
    if field_text.is_empty() {
        return Ok(None);
    }
    let parts: Vec<&str> = field_text.split(';').collect();
    misc::rect_wh(&parts).map(Some)
}

impl CommandParser for IfParser {
    fn bare_keywords(&self) -> &'static [&'static str] {
        // Blank-detail displayed rows copied bare.
        &[
            "IF MESSAGE",
            "IF FILE EXISTS",
            "IF CLIPBOARD",
            "IF WINDOW EXISTS",
            "IF WINDOW IN FOCUS",
            "IF PROCESS EXISTS",
        ]
    }

    fn field_keywords(&self) -> &'static [&'static str] {
        &[
            "IF MESSAGE",
            "IF FILE EXISTS",
            "IF CLIPBOARD EQUALS",
            // `describe()` label of `IF CLIPBOARD EQUALS`.
            "IF CLIPBOARD",
            "IF WINDOW EXISTS",
            "IF WINDOW IN FOCUS",
            "IF PROCESS EXISTS",
            "IF ITERATION EQUALS",
            // `describe()` label of `IF ITERATION EQUALS`.
            "IF ITERATION",
            "IF PIXEL COLOR EQUALS",
            // `describe()` label of `IF PIXEL COLOR EQUALS`.
            "IF PIXEL COLOR",
            "IF PIXEL FOUND",
            "IF IMAGE",
        ]
    }

    fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String> {
        if let MatchedLine::Bare { keyword } = matched {
            return Ok(match keyword {
                "IF MESSAGE" => mcr::shared_command(IfMessageCommand {
                    message_text: String::new(),
                }),
                "IF FILE EXISTS" => mcr::shared_command(IfFileExistsCommand {
                    filename: String::new(),
                }),
                "IF CLIPBOARD" => mcr::shared_command(IfClipboardCommand {
                    compared_text: String::new(),
                    contains: false,
                    not_equals: false,
                    compare_type: ClipboardCompareType::Equals,
                }),
                "IF WINDOW EXISTS" => mcr::shared_command(IfWindowExistsCommand {
                    window_name: String::new(),
                    treat_as_regex: false,
                }),
                "IF WINDOW IN FOCUS" => mcr::shared_command(IfWindowInFocusCommand {
                    window_name: String::new(),
                    treat_as_regex: false,
                }),
                "IF PROCESS EXISTS" => mcr::shared_command(IfProcessExistsCommand {
                    process_name: String::new(),
                    treat_as_regex: false,
                }),
                _ => return Err(format!("no parser for bare `{keyword}`")),
            });
        }
        let (keyword, fields) = fields(matched)?;
        Ok(match keyword {
            // Single escaped text field like TYPE TEXT (see
            // `escaped_text_field`): re-join the tail so
            // authored text containing the raw " : " separator
            // is shown in full instead of truncating at
            // `fields[1]`, minus a copied row's trailing blank
            // detail columns.
            "IF MESSAGE" => mcr::shared_command(IfMessageCommand {
                message_text: escaped_text_field(&fields)?,
            }),
            // Single raw text field: re-join the tail so a
            // filename containing `" : "` is checked in full
            // instead of truncating at `fields[1]`.
            "IF FILE EXISTS" => mcr::shared_command(IfFileExistsCommand {
                filename: joined_tail(&fields)?,
            }),
            // `IF CLIPBOARD EQUALS : <text> : <notEquals> : <compareType>` —
            // CompareType is the int discriminant; `contains` is derived
            // (the specified reads only CompareType at evaluation).
            //
            // C#: `NOTEquals`,
            // `Contains` and `CompareType` are read inside ONE try —
            // missing tail fields leave the defaults
            // (false/false/Equals) instead of aborting. The assignments are
            // sequential, so a present `array[2]` survives a missing
            // `array[3]`.
            "IF CLIPBOARD EQUALS" | "IF CLIPBOARD" => {
                // The compared text is a middle field, like SET
                // CLIPBOARD's stored text: a raw `" : "` inside
                // it (or the writer's own line for a text ending
                // in `" :"` with a non-default tail) shifts the
                // notEquals/compareType tail. That tail only ever
                // holds `0`/`1` then `0`..=`3`, so past the
                // canonical four fields anchor it to the last
                // two fields and re-join the text between when
                // they look like the tail and the positional
                // fields do not (the REPEAT prompt anchoring);
                // extra trailing fields after a positional tail
                // stay ignored. A text ending in `" :"` merges
                // its colon into the flag field (`a : : 1 : 2`
                // splits to `a`, `: 1`, `2`), so a `: 0`/`: 1`
                // flag anchors too, with the colon returned to
                // the text — including at the canonical length.
                // With no tail-like pair anywhere and a non-flag
                // positional field, the whole tail is the
                // compared text at the defaults.
                // A copied displayed row carries two trailing
                // blank detail columns after the shown text;
                // drop exactly those when no flag-like field
                // remains after the text, instead of absorbing
                // them into it. A canonical line's
                // notEquals/compareType tail keeps its existing
                // reading.
                let fields = {
                    let stripped = without_trailing_blank_columns(&fields, 2);
                    if stripped.len() < fields.len()
                        && stripped[2..]
                            .iter()
                            .all(|f| flag_value(f).is_none() && colon_flag_value(f).is_none())
                    {
                        stripped
                    } else {
                        &fields[..]
                    }
                };
                let flag_like = |f: &str| flag_value(f).is_some();
                // The compare type may carry its dialog/enum name
                // (`Contains`, `Greater Than`, …) instead of the
                // discriminant; it anchors the tail the same way.
                let compare_like = |f: &str| {
                    matches!(f.trim(), "0" | "1" | "2" | "3")
                        || matches!(
                            misc::enum_name_key(f).as_str(),
                            "equals" | "contains" | "greaterthan" | "empty"
                        )
                };
                let pair_like = |a: &str, b: &str| flag_like(a) && compare_like(b);
                let colon_flag = colon_flag_value;
                let anchored = fields.len() >= 4
                    && (pair_like(fields[fields.len() - 2], fields[fields.len() - 1])
                        || (colon_flag(fields[fields.len() - 2]).is_some()
                            && compare_like(fields[fields.len() - 1])))
                    && !pair_like(fields[2], fields[3]);
                let rejoined = !anchored
                    && fields.len() > 2
                    && !flag_like(fields[2])
                    && (fields.len() == 3
                        || (fields.len() == 4 && !compare_like(fields[3]))
                        || (fields.len() > 4
                            && !pair_like(fields[fields.len() - 2], fields[fields.len() - 1])));
                let (text, tail) = if anchored {
                    let colon = colon_flag(fields[fields.len() - 2]);
                    let mut text = fields[1..fields.len() - 2].join(" : ");
                    if colon.is_some() {
                        text.push_str(" :");
                    }
                    (
                        text,
                        Some((
                            colon
                                .or_else(|| flag_value(fields[fields.len() - 2]))
                                .unwrap_or(false),
                            fields[fields.len() - 1],
                        )),
                    )
                } else if rejoined {
                    (fields[1..].join(" : "), None)
                } else {
                    (
                        field(fields, 1)?.to_string(),
                        match (fields.get(2), fields.get(3)) {
                            (Some(f2), f3) => {
                                Some((flag_value(f2).unwrap_or(false), f3.copied().unwrap_or("")))
                            }
                            _ => None,
                        },
                    )
                };
                let mut not_equals = false;
                let mut contains = false;
                let mut compare_type = ClipboardCompareType::Equals;
                if let Some((f2, f3)) = tail {
                    not_equals = f2;
                    // The discriminant may be spelled with the
                    // dialog/enum name (`Contains`, `Greater
                    // Than`, `Empty`, `Equals`): a hand-authored
                    // name used to fall through to Equals and
                    // flip the branch, unlike every other named
                    // field. Unknown spellings keep the Equals
                    // fallback, and `contains` stays derived
                    // from the compare type as with `1`.
                    compare_type = match misc::enum_name_key(f3).as_str() {
                        "1" | "contains" => ClipboardCompareType::Contains,
                        "2" | "greaterthan" => ClipboardCompareType::GreaterThan,
                        "3" | "empty" => ClipboardCompareType::Empty,
                        _ => ClipboardCompareType::Equals,
                    };
                    contains = compare_type == ClipboardCompareType::Contains;
                }
                mcr::shared_command(IfClipboardCommand {
                    compared_text: crate::unescape_text(&text),
                    contains,
                    not_equals,
                    compare_type,
                })
            }
            "IF WINDOW EXISTS" => {
                let (window_name, treat_as_regex) = caption_and_regex_flag(&fields, false)?;
                mcr::shared_command(IfWindowExistsCommand {
                    window_name,
                    treat_as_regex,
                })
            }
            "IF WINDOW IN FOCUS" => {
                let (window_name, treat_as_regex) = caption_and_regex_flag(&fields, false)?;
                mcr::shared_command(IfWindowInFocusCommand {
                    window_name,
                    treat_as_regex,
                })
            }
            // Regex flag in field 2 (older files may omit it).
            "IF PROCESS EXISTS" => {
                let (process_name, treat_as_regex) = caption_and_regex_flag(&fields, false)?;
                mcr::shared_command(IfProcessExistsCommand {
                    process_name,
                    treat_as_regex,
                })
            }
            "IF ITERATION EQUALS" | "IF ITERATION" => mcr::shared_command(IfCurIterCommand {
                iteration_number: parse_int64_saturating(field(&fields, 1)?)?,
                mod_flag: flag_field(&fields, 2),
            }),
            // Copied displayed columns: the colour alone in
            // hex (see `parse_describe_hex_color`), with the
            // unshown coordinates/flag at their defaults, plus
            // any trailing blank detail columns the copied row
            // carries. The canonical line always carries the
            // coordinate pair, so a sole hex field intercepts
            // nothing.
            "IF PIXEL COLOR EQUALS" | "IF PIXEL COLOR"
                if fields.len() >= 2
                    && fields[2..].iter().all(|f| f.trim().is_empty())
                    && parse_describe_hex_color(fields[1]).is_some() =>
            {
                mcr::shared_command(IfPixelColorCommand {
                    relative_coordinates: false,
                    x: 0,
                    y: 0,
                    color: parse_describe_hex_color(fields[1]).unwrap(),
                    not_equals: false,
                })
            }
            "IF PIXEL COLOR EQUALS" | "IF PIXEL COLOR" => {
                let (x, y, relative) = pixel_xy(&fields)?;
                mcr::shared_command(IfPixelColorCommand {
                    relative_coordinates: relative,
                    x,
                    y,
                    color: parse_color(field(&fields, 3)?)?,
                    not_equals: flag_field(&fields, 4),
                })
            }
            // Copied displayed columns, like FIND PIXEL.
            "IF PIXEL FOUND"
                if fields.len() == 2 && parse_describe_hex_color(fields[1]).is_some() =>
            {
                mcr::shared_command(IfPixelFoundCommand {
                    color: parse_describe_hex_color(fields[1]).unwrap(),
                    foreground_window_only: false,
                    search_in_rect: false,
                    rectangle_to_search_in: Rect::EMPTY,
                })
            }
            "IF PIXEL FOUND" => mcr::shared_command(IfPixelFoundCommand {
                color: parse_color(field(&fields, 1)?)?,
                // C# reads `array[2]` unguarded in the object initializer —
                // a 2-field line throws IndexOutOfRange and aborts the load.
                foreground_window_only: flag_value(field(&fields, 2)?).unwrap_or(false),
                search_in_rect: flag_field(&fields, 3),
                rectangle_to_search_in: pixel_rect(&fields)?,
            }),
            // `IF IMAGE : <b64> : <posMouse> : <similarity> : <notFound> :
            //  <L;T;W;H region>` — base64 payload passes through raw.
            "IF IMAGE" => {
                // Bare-name displayed row copied into a `.mcr`
                // (no detail columns are shown for this
                // command), with or without its trailing blank
                // detail columns: load with the unshown payload
                // at its empty default instead of aborting the
                // whole load, like FIND IMAGE; a present but
                // malformed payload keeps its parse error.
                if fields.len() == 1 || fields[1..].iter().all(|f| f.trim().is_empty()) {
                    return Ok(mcr::shared_command(IfImageCommand::try_from_base64("")?));
                }
                let mut c = IfImageCommand::try_from_base64(field(&fields, 1)?)?;
                c.position_mouse_to_img = flag_field(&fields, 2);
                if let Some(s) = fields.get(3) {
                    c.similarity = parse_int(s)?;
                }
                c.not_found = flag_field(&fields, 4);
                if let Some(r) = fields.get(5) {
                    c.search_region = search_region(r)?;
                }
                mcr::shared_command(c)
            }
            _ => return Err(format!("no parser for `{keyword}`")),
        })
    }
}

// ---------------------------------------------------------------------------
// Registry assembly
// ---------------------------------------------------------------------------

/// Register every command parser with the global `mcr` registry. Idempotent —
/// safe to call from `mcr::parse_commands` and `lib.rs` alike.
pub fn register_all() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        mcr::register_command_parser(Box::new(FlowParser));
        mcr::register_command_parser(Box::new(InputParser));
        mcr::register_command_parser(Box::new(WaitParser));
        mcr::register_command_parser(Box::new(IfParser));
        // The misc/window/screen family keeps its own impl in
        // `commands::misc` (field order quirks documented there).
        misc::register_misc_parser();
    });
}

#[cfg(test)]
mod tests {
    use super::{key_code_strict, parse_mouse};
    use crate::command::MacroCommand;
    use crate::primitives::{CoordinatesMode, MouseEventCodes};

    #[test]
    fn displayed_command_names_load_as_their_file_keywords() {
        // Five commands are shown in the command list (and insert
        // menu) under a name that is not their file keyword:
        // END IF/ENDIF, END REPEAT/ENDREPEAT, OPEN URL/OPEN
        // WEBSITE, DIAL-UP/VPN/RASCONNECT, WAIT FOR WINDOW/WAIT
        // FOR. A hand-authored line using the displayed name
        // matched no keyword and was silently dropped on load —
        // an END IF/END REPEAT loss broke the block structure,
        // the rest vanished — and a save baked the loss in.
        // They load as the same commands and re-save canonically.
        let cases = [
            ("END IF", "ENDIF"),
            ("end repeat", "ENDREPEAT"),
            (
                "OPEN URL : https://example.com",
                "OPEN WEBSITE : https://example.com",
            ),
            ("DIAL-UP/VPN : Work VPN", "RASCONNECT : Work VPN"),
            (
                "WAIT FOR WINDOW : Notepad : appear : 5000 : 0",
                "WAIT FOR : Notepad : appear : 5000 : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands = crate::mcr::parse_commands(line).unwrap();
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
    }

    #[test]
    fn describe_labels_load_as_their_file_keywords() {
        // Three IF commands carry a `describe()` label shorter than
        // both their command-list name and their file keyword:
        // IF CLIPBOARD, IF ITERATION and IF PIXEL COLOR (the
        // `... EQUALS` forms). A hand-authored line using the
        // describe label matched no keyword and was silently
        // dropped on load, taking the whole conditional with it,
        // and a save baked the loss in. They load as the same
        // commands and re-save with the canonical keyword.
        let cases = [
            (
                "IF CLIPBOARD : hello : 1 : 2",
                "IF CLIPBOARD EQUALS : hello : 1 : 2",
            ),
            ("if iteration : 3 : 1", "IF ITERATION EQUALS : 3 : 1"),
            (
                "IF PIXEL COLOR : 10 : 20 : 255 : 0",
                "IF PIXEL COLOR EQUALS : 10 : 20 : 255 : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands = crate::mcr::parse_commands(line).unwrap();
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
    }

    #[test]
    fn describe_detail_columns_of_input_commands_load() {
        // MOUSE and KEYBOARD are the two commands whose
        // `describe()` detail columns are event-first, unlike
        // their file lines: the list shows `MOUSE | Click |
        // X = 10 | Y = 20` and `KEYBOARD | KeyDown | "A"`, while
        // the file writes `Mouse : 10 : 20 : Click ...` and
        // `Keyboard : A : KeyDown`. A hand-authored line copying
        // the displayed columns aborted the whole load for MOUSE
        // (`int.Parse("Click")`) and silently loaded as key 0 /
        // KeyUp — a no-op — for KEYBOARD. The displayed forms
        // load as the same commands and re-save canonically;
        // canonical lines are untouched (no key is named
        // KeyDown/KeyUp/KeyPress, and no canonical mouse X field
        // is an event name followed by an `X =` column).
        let cases = [
            (
                "MOUSE : Click : X = 10 : Y = 20",
                "Mouse : 10 : 20 : Click : 0 : 0 : 0",
            ),
            (
                "MOUSE : Move : Rel X = -5 : Rel Y = 7",
                "Mouse : R-5 : R7 : Move : 0 : 0 : 0",
            ),
            (
                "MOUSE : LeftButtonDown : Offset X = 3 : Offset Y = -4",
                "Mouse : C3 : C-4 : LeftButtonDown : 0 : 0 : 0",
            ),
            (
                "MOUSE : Wheel : Wheel: -120",
                "Mouse : 0 : 0 : Wheel : -120 : 0 : 0",
            ),
            (
                "MOUSE : HorizontalWheel : HorizontalWheel: 120 : ",
                "Mouse : 0 : 0 : HorizontalWheel : 120 : 0 : 0",
            ),
            // An undefined event code displays as its number
            // (`MouseEventCodes::Other` renders decimal, like
            // `Enum.ToString`), so the copied columns put that
            // number in the X slot: `MOUSE | 523 | X = 10 |
            // Y = 20`. That aborted the whole load on the
            // `X =` column read as Y, even though the canonical
            // line it came from (`Mouse : 10 : 20 : 523 …`)
            // loads fine. No valid canonical line can match —
            // its Y field is never an `X =` column — so the
            // numeric event loads and re-saves canonically.
            (
                "MOUSE : 523 : X = 10 : Y = 20",
                "Mouse : 10 : 20 : 523 : 0 : 0 : 0",
            ),
            (
                "MOUSE : -3 : Rel X = -5 : Rel Y = 7 : ",
                "Mouse : R-5 : R7 : -3 : 0 : 0 : 0",
            ),
            ("KEYBOARD : KeyDown : \"A\"", "Keyboard : A : KeyDown"),
            (
                "KEYBOARD : KeyUp : \"Enter\" : ",
                "Keyboard : Enter : KeyUp",
            ),
            ("keyboard : keypress : \"F5\"", "Keyboard : F5 : KeyPress"),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
        // A numeric event with malformed coordinate columns
        // still aborts, and a plain canonical line whose X
        // happens to be an event-code number keeps its
        // positional reading.
        assert!(crate::mcr::parse_commands("MOUSE : 523 : X = wide : Y = 20").is_err());
        let commands = crate::mcr::parse_commands("Mouse : 523 : 10 : 20").unwrap();
        assert_eq!(
            commands[0].lock().unwrap().to_line(),
            "Mouse : 523 : 10 : 20 : 0 : 0 : 0"
        );
    }

    #[test]
    fn parse_mouse_boundary_values_round_trip() {
        // i32 extremes survive parse + serialize verbatim on every
        // numeric field (coords, wheel delta, randomize).
        let m = parse_mouse(&[
            "Mouse",
            "-2147483648",
            "2147483647",
            "Wheel",
            "-2147483648",
            "1",
            "-5",
        ])
        .unwrap();
        assert_eq!(m.mouse_x, i32::MIN);
        assert_eq!(m.mouse_y, i32::MAX);
        assert_eq!(m.mouse_event_code, MouseEventCodes::Wheel);
        assert_eq!(m.wheel_delta, i32::MIN);
        assert!(m.use_current_position_ignore_xy);
        assert_eq!(m.randomize_coordinates_by, -5);
        assert_eq!(
            m.to_line(),
            "Mouse : -2147483648 : 2147483647 : Wheel : -2147483648 : 1 : -5"
        );

        // One past the i32 range is an int.Parse error, not a clamp.
        assert!(parse_mouse(&["Mouse", "2147483648", "0", "Click"]).is_err());
        assert!(parse_mouse(&["Mouse", "0", "-2147483649", "Click"]).is_err());
        assert!(parse_mouse(&["Mouse", "0", "0", "Wheel", "2147483648"]).is_err());
    }

    #[test]
    fn parse_mouse_optional_field_boundaries() {
        // Wheel REQUIRES its delta field; HorizontalWheel defaults to 0
        // without one (older short lines); other events keep a present
        // delta dormant (see the dedicated test below).
        assert!(parse_mouse(&["Mouse", "1", "2", "Wheel"]).is_err());
        let h = parse_mouse(&["Mouse", "1", "2", "HorizontalWheel"]).unwrap();
        assert_eq!(h.wheel_delta, 0);
        let c = parse_mouse(&["Mouse", "1", "2", "Click", "7"]).unwrap();
        assert_eq!(c.wheel_delta, 7);

        // useCurXY is the exact string "1" — "01"/"true" are false —
        // and a missing randCoords defaults to 0.
        let m = parse_mouse(&["Mouse", "C-10", "C20", "Move", "0", "01"]).unwrap();
        assert_eq!(
            m.coordinates_mode,
            CoordinatesMode::RelativeToCurrentMousePosition
        );
        assert!(!m.use_current_position_ignore_xy);
        assert_eq!(m.randomize_coordinates_by, 0);
        let m = parse_mouse(&["Mouse", "1", "2", "Move", "0", "true"]).unwrap();
        assert!(!m.use_current_position_ignore_xy);
    }

    #[test]
    fn parse_mouse_keeps_dormant_wheel_delta_for_non_wheel_events() {
        // The edit dialog preserves the stored delta when the event
        // is switched away from Wheel/HorizontalWheel (so switching
        // back restores it) and `to_line` always writes the field.
        // The parser must keep a valid value too, or a save/reload
        // (or a copy/paste clone through the serialized line)
        // silently resets it to 0. Playback ignores the delta for
        // non-wheel events, so keeping it changes nothing there.
        let c = parse_mouse(&["Mouse", "1", "2", "Click", "-7", "0", "0"]).unwrap();
        assert_eq!(c.wheel_delta, -7);
        assert_eq!(c.to_line(), "Mouse : 1 : 2 : Click : -7 : 0 : 0");

        let m = parse_mouse(&["Mouse", "1", "2", "Move", "-2147483648"]).unwrap();
        assert_eq!(m.wheel_delta, i32::MIN);

        let s = parse_mouse(&["Mouse", "1", "2", "523", "9"]).unwrap();
        assert_eq!(s.wheel_delta, 9);

        // A malformed or out-of-range dormant field still loads as
        // 0, exactly as when the field was ignored entirely: files
        // that load today must not start failing.
        let bad = parse_mouse(&["Mouse", "1", "2", "Click", "abc"]).unwrap();
        assert_eq!(bad.wheel_delta, 0);
        let over = parse_mouse(&["Mouse", "1", "2", "Click", "2147483648"]).unwrap();
        assert_eq!(over.wheel_delta, 0);
    }

    #[test]
    fn coordinate_prefix_tolerates_case_and_padding_variants() {
        // Hand-authored relative coordinates: the `R`/`C` prefix was
        // recognised only in its exact uppercase, unpadded spelling,
        // so `r10`, `c-5` or a stray extra space (` R10`, the padding
        // every numeric/flag/event field already tolerates) aborted
        // the whole file load with an integer-parse error instead of
        // loading as the relative move it plainly spells. The Y
        // field keeps its own optional prefix in these spellings —
        // and a plain Y stays whole, unlike the canonical blind
        // first-char drop, which only the exact spelling triggers.
        let m = parse_mouse(&["Mouse", "r10", "r20", "Move", "0", "0", "0"]).unwrap();
        assert_eq!((m.mouse_x, m.mouse_y), (10, 20));
        assert_eq!(m.coordinates_mode, CoordinatesMode::RelativeToForegroundWnd);
        assert_eq!(m.to_line(), "Mouse : R10 : R20 : Move : 0 : 0 : 0");

        let m = parse_mouse(&["Mouse", " c-5 ", "7", "Move", "0", "0", "0"]).unwrap();
        assert_eq!((m.mouse_x, m.mouse_y), (-5, 7));
        assert_eq!(
            m.coordinates_mode,
            CoordinatesMode::RelativeToCurrentMousePosition
        );

        let m = parse_mouse(&["Mouse", " R10", " R20", "Move", "0", "0", "0"]).unwrap();
        assert_eq!((m.mouse_x, m.mouse_y), (10, 20));
        assert_eq!(m.coordinates_mode, CoordinatesMode::RelativeToForegroundWnd);

        // The same prefix on IF PIXEL COLOR EQUALS.
        let cmds =
            crate::mcr::parse_commands("IF PIXEL COLOR EQUALS : r10 : r20 : 255 : 0").unwrap();
        assert_eq!(
            cmds[0].lock().unwrap().to_line(),
            "IF PIXEL COLOR EQUALS : R10 : R20 : 255 : 0"
        );

        // Canonical spellings keep the blind Y drop exactly, and a
        // genuinely malformed prefixed coordinate still errors.
        let m = parse_mouse(&["Mouse", "R10", "20", "Move", "0", "0", "0"]).unwrap();
        assert_eq!((m.mouse_x, m.mouse_y), (10, 0));
        assert!(parse_mouse(&["Mouse", "rX", "r20", "Move"]).is_err());
        assert!(parse_mouse(&["Mouse", "r10", "rX", "Move"]).is_err());
    }

    #[test]
    fn wait_mode_tolerates_case_and_padding_variants() {
        // Hand-authored WAIT FOR / WAIT FOR PROCESS lines: the mode
        // field was matched exactly, so `Appear`/`APPEAR`/padded
        // spellings silently flipped an appear-wait to disappear
        // (and re-saved that way) — the same silent-default trap
        // the mouse/keyboard event parsers already tolerate.
        // Canonical re-serialization proves the parsed direction.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for (line, expected) in [
            (
                "WAIT FOR : Notepad : Appear : 5000 : 0",
                "WAIT FOR : Notepad : appear : 5000 : 0",
            ),
            (
                "WAIT FOR : Notepad : APPEAR : 0 : 1",
                "WAIT FOR : Notepad : appear : 0 : 1",
            ),
            (
                "WAIT FOR PROCESS : notepad :  appear  : 100 : 0",
                "WAIT FOR PROCESS : notepad : appear : 100 : 0",
            ),
            (
                "WAIT FOR : Notepad : Disappear : 5000 : 0",
                "WAIT FOR : Notepad : disappear : 5000 : 0",
            ),
            // Caption ending in " :" merges its colon into the mode
            // field; the merged spelling gets the same tolerance.
            (
                "WAIT FOR : Notepad : : Appear : 5000 : 0",
                "WAIT FOR : Notepad : : appear : 5000 : 0",
            ),
            // Overlapping-separator caption anchoring on the tail.
            (
                "WAIT FOR : a :: : b : Appear : 5000 : 0",
                "WAIT FOR : a :: : b : appear : 5000 : 0",
            ),
            // Genuinely unknown modes keep the disappear fallback.
            (
                "WAIT FOR : Notepad : vanish : 5000 : 0",
                "WAIT FOR : Notepad : disappear : 5000 : 0",
            ),
        ] {
            assert_eq!(round_trip(line), expected, "`{line}`");
        }
    }

    #[test]
    fn padded_flag_fields_tolerate_padding_variants() {
        // Hand-authored lines with extra spaces around a `0`/`1`
        // flag field (`:  1`, or a trailing space at end of line):
        // every flag read compared the field exactly to `"1"`, so a
        // padded `1` silently loaded as false and re-saved as `0`
        // — regex matching, not-equals, prompt-for-value and the
        // like flipped off. Numeric fields already tolerate the
        // padding (`int.Parse` grammar) and the word fields trim
        // (mouse/keyboard events, WAIT mode); flags were the odd
        // one out. Only padding is tolerated: `01`/`true` stay
        // false, as the mouse `useCurXY` pin requires.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for (line, expected) in [
            // Regex flag as the last field, padded both ways.
            (
                "WAIT FOR : Notepad : appear : 5000 :  1",
                "WAIT FOR : Notepad : appear : 5000 : 1",
            ),
            (
                "IF WINDOW EXISTS : Notepad : 1 ",
                "IF WINDOW EXISTS : Notepad : 1",
            ),
            // Caption ending in " :" merges its colon into the
            // flag field; the merged spelling tolerates padding
            // after the colon too.
            (
                "CLOSE WINDOW : Notepad : :  1",
                "CLOSE WINDOW : Notepad : : 1",
            ),
            // Middle-field text before its flag (anchoring path);
            // prompt mode masks the stored text on save.
            (
                "SET CLIPBOARD : hello :  1 : prompt",
                "SET CLIPBOARD :  : 1 : prompt",
            ),
            // Not-equals flag and compare-type discriminant.
            (
                "IF CLIPBOARD EQUALS : hello :  1 :  2",
                "IF CLIPBOARD EQUALS : hello : 1 : 2",
            ),
            // Prompt-for-repeats flag; the setter zeroes the count.
            (
                "REPEAT : 0 :  1 : 0 : How many : 0 : 0",
                "REPEAT : 0 : 1 : 0 : How many : 0 : 0",
            ),
            // Foreground-only flag.
            (
                "FIND PIXEL : 255 :  1 : 0 : 0 : 0 : 0 : 0",
                "FIND PIXEL : 255 : 1 : 0 : 0 : 0 : 0 : 0",
            ),
            // Run-as-administrator flag after raw arguments.
            (
                "OPEN FILE : tool.exe : args :  1",
                "OPEN FILE : tool.exe : args : 1",
            ),
            // Non-padding spellings stay false.
            (
                "IF WINDOW EXISTS : Notepad : 01",
                "IF WINDOW EXISTS : Notepad : 0",
            ),
            (
                "IF WINDOW EXISTS : Notepad : true",
                "IF WINDOW EXISTS : Notepad : 0",
            ),
        ] {
            assert_eq!(round_trip(line), expected, "`{line}`");
        }
    }

    /// `KeyboardCommand.GetCodeByKey` boundary pins (audit w4 §4.8 / T9).
    /// The C# does `key.IndexOf("KeyCode") > -1` (culture-sensitive
    /// contains ANYWHERE) then `int.Parse(key.Substring(7))` — an
    /// ABSOLUTE UTF-16 offset, NOT the match position. These edges are
    /// load-bearing quirks; the reference (`MacroRecorder` analysis +
    /// audit/w2-engine-edge-cases.md:85) behaves identically.
    #[test]
    fn key_code_strict_prefix_and_whitespace() {
        // Canonical escape.
        assert_eq!(key_code_strict("KeyCode5"), Ok(5));
        assert_eq!(key_code_strict("KeyCode0"), Ok(0));
        // `int.Parse` allows surrounding whitespace; this implementation trims the
        // tail first — same result either way.
        assert_eq!(key_code_strict("KeyCode 42 "), Ok(42));
        assert_eq!(key_code_strict("KeyCode\t7"), Ok(7));
        // `int.Parse` accepts a sign — a negative "key code" parses.
        assert_eq!(key_code_strict("KeyCode-5"), Ok(-5));
        // Unknown names fall through to the key-name table (unknown -> 0).
        assert_eq!(key_code_strict("Bogus"), Ok(0));
        assert_eq!(key_code_strict("Return"), Ok(13));
        // The escape word tolerates ASCII case and leading padding
        // like every other key name (it used to degrade to key 0).
        assert_eq!(key_code_strict("keycode5"), Ok(5));
        assert_eq!(key_code_strict("KEYCODE5"), Ok(5));
        assert_eq!(key_code_strict(" KeyCode5"), Ok(5));
    }

    #[test]
    fn printscreen_alias_parses_to_snapshot_vk() {
        // The hotkey surfaces label VK 44 "PrintScreen" while the
        // Keyboard table's canonical name is "Snapshot"; a
        // hand-authored line using the displayed name used to load
        // as key 0 ("none"), play back as a no-op, and re-save with
        // the intent destroyed. It must parse to 44 and round-trip
        // through the canonical spelling. "Print" stays VK 42.
        assert_eq!(key_code_strict("PrintScreen"), Ok(44));
        assert_eq!(key_code_strict("Snapshot"), Ok(44));
        assert_eq!(key_code_strict("Print"), Ok(42));
        let cmds = crate::mcr::parse_commands("Keyboard : PrintScreen : KeyPress").unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].lock().unwrap().to_line(),
            "Keyboard : Snapshot : KeyPress"
        );
    }

    #[test]
    fn keyboard_displayed_name_case_and_padding_round_trip() {
        // Hand-authored Keyboard lines using the name the hotkey
        // surfaces display (`PageUp`, `LWin`), a lowercase key, or
        // extra spaces around the separator used to load as key 0 /
        // KeyUp and re-save with the intent destroyed. They now
        // parse to the intended key/event and serialize in the
        // canonical spelling, which is a fixed point.
        let round_trip = |line: &str| -> String {
            let cmds = crate::mcr::parse_commands(line).unwrap();
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        assert_eq!(
            round_trip("Keyboard : PageUp : KeyPress"),
            "Keyboard : PageUP : KeyPress"
        );
        assert_eq!(
            round_trip("Keyboard : LWin : keydown"),
            "Keyboard : LWindows : KeyDown"
        );
        assert_eq!(
            round_trip("Keyboard :  enter : KEYPRESS"),
            "Keyboard : Enter : KeyPress"
        );
        // The digit row displays as the bare digit on the hotkey
        // surfaces; a hand-authored line using it used to load as
        // key 0 ("none") and re-save with the intent destroyed.
        assert_eq!(
            round_trip("Keyboard : 5 : KeyPress"),
            "Keyboard : D5 : KeyPress"
        );
        // Canonical form is unchanged and stable.
        assert_eq!(
            round_trip("Keyboard : PageUP : KeyPress"),
            "Keyboard : PageUP : KeyPress"
        );
    }

    #[test]
    fn keyboard_punctuation_glyph_round_trip() {
        // Hand-authored Keyboard lines naming a punctuation key by
        // its glyph (`;`, `-`, …) used to load as key 0 ("none"),
        // play back as a no-op, and re-save with the intent
        // destroyed — the recorded spelling of the same key is the
        // opaque `KeyCode186`. They now parse to the OEM key and
        // serialize in the canonical spelling, a fixed point.
        for (glyph, vk) in [
            (";", 186),
            ("=", 187),
            (",", 188),
            ("-", 189),
            (".", 190),
            ("/", 191),
            ("`", 192),
            ("[", 219),
            ("\\", 220),
            ("]", 221),
            ("'", 222),
        ] {
            let line = format!("Keyboard : {glyph} : KeyPress");
            let cmds = crate::mcr::parse_commands(&line).unwrap();
            assert_eq!(cmds.len(), 1, "`{line}`");
            let saved = cmds[0].lock().unwrap().to_line();
            assert_eq!(
                saved,
                format!("Keyboard : KeyCode{vk} : KeyPress"),
                "`{line}`"
            );
            let cmds = crate::mcr::parse_commands(&saved).unwrap();
            assert_eq!(cmds[0].lock().unwrap().to_line(), saved, "`{saved}`");
        }
    }

    #[test]
    fn key_code_strict_embedded_substring_edges() {
        // `IndexOf("KeyCode")` hits at ANY position, but `Substring(7)`
        // is absolute: with a non-empty prefix the tail starts inside
        // the literal "KeyCode" letters -> `int.Parse` throws -> the
        // strict parser errors (C# FormatException aborts the read).
        // "xxKeyCode5": units 0-6 = "xxKeyCo", tail = "de5" -> Err.
        assert!(key_code_strict("xxKeyCode5").is_err());
        // Even a 1-char prefix breaks it: "xKeyCode5" -> tail "e5".
        assert!(key_code_strict("xKeyCode5").is_err());
        // "KeyCode" must be followed by a parseable int.
        assert!(key_code_strict("KeyCode").is_err()); // empty tail
        assert!(key_code_strict("KeyCode5x").is_err()); // trailing junk
        assert!(key_code_strict("KeyCode99999999999").is_err()); // i32 overflow
                                                                 // Culture-sensitive contains edges (en-US CurrentCulture):
                                                                 // U+00AD soft hyphen is collation-ignorable so `IndexOf` still
                                                                 // hits — but `Substring(7)` counts it as a real unit, leaving
                                                                 // "e5" -> Err (same arithmetic as C#).
        assert!(key_code_strict("Key\u{AD}Code5").is_err());
        // U+212A KELVIN SIGN compares equal to 'K' — the contains hits
        // and Substring(7) lands exactly on the digit.
        assert_eq!(key_code_strict("\u{212A}eyCode5"), Ok(5));
    }

    #[test]
    fn hand_authored_separator_spellings_and_keycode_case_round_trip() {
        // Hand-authored separator spellings — no space around the
        // colon (`GOTO:top`), or tab/NBSP instead of the canonical
        // spaces — used to match no keyword at all, so the whole
        // command was silently dropped on load and a save baked
        // the loss in; a tab separator between later fields made
        // the build fail and aborted the whole file instead. The
        // lowercase `keycode<n>` escape likewise degraded to key
        // 0 ("none") while every other key name tolerates case.
        // All of these must load as the intended command and
        // re-save in the canonical spelling (a fixed point),
        // while payload colons stay verbatim and unknown lines
        // still skip.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let saved = cmds[0].lock().unwrap().to_line();
            let cmds = crate::mcr::parse_commands(&saved).unwrap();
            assert_eq!(cmds[0].lock().unwrap().to_line(), saved, "`{saved}`");
            saved
        };
        for line in [
            "GOTO:top",
            "GOTO: top",
            "GOTO :top",
            "GOTO\t:\ttop",
            "GOTO\u{A0}:\u{A0}top",
            "GOTO :\ttop",
            "goto:top",
        ] {
            assert_eq!(round_trip(line), "GOTO : top", "`{line}`");
        }
        // Later-field separators get the same tolerance, including
        // the fully bare-colon form.
        assert_eq!(
            round_trip("Mouse:1:2:Click"),
            "Mouse : 1 : 2 : Click : 0 : 0 : 0"
        );
        assert_eq!(
            round_trip("Mouse : 1\t:\t2 : Click"),
            "Mouse : 1 : 2 : Click : 0 : 0 : 0"
        );
        assert_eq!(round_trip("DELAY:500"), "DELAY : 500");
        // The delay prefix tolerates the same spellings.
        let cmds = crate::mcr::parse_commands("100:GOTO:top").unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].lock().unwrap().to_line(), "DELAY : 100");
        assert_eq!(cmds[1].lock().unwrap().to_line(), "GOTO : top");
        // Payload colons are verbatim: a bare colon after the
        // keyword is the separator, later colons are payload.
        assert_eq!(
            round_trip("TYPE TEXT:meet at 12:30"),
            "TYPE TEXT : meet at 12:30"
        );
        assert_eq!(
            round_trip("OPEN WEBSITE:https://example.com/a:b"),
            "OPEN WEBSITE : https://example.com/a:b"
        );
        assert_eq!(round_trip("GOTO:a:b"), "GOTO : a:b");
        // `keycode<n>` in any ASCII case (and padded like every
        // other key name) is the same escape; saving writes the
        // canonical spelling.
        for line in [
            "Keyboard : keycode186 : KeyPress",
            "Keyboard : KEYCODE186 : KeyPress",
            "Keyboard : Keycode186 : KeyPress",
            "Keyboard :  KeyCode186 : KeyPress",
            "Keyboard:keycode186:KeyPress",
        ] {
            assert_eq!(
                round_trip(line),
                "Keyboard : KeyCode186 : KeyPress",
                "`{line}`"
            );
        }
        assert_eq!(key_code_strict("keycode5"), Ok(5));
        assert_eq!(key_code_strict("KEYCODE0"), Ok(0));
        // Unknown commands still skip, and the bare-keyword
        // quirk is unchanged: `ENDIF:` is not an ENDIF.
        let cmds = crate::mcr::parse_commands("ENDIF:\nNOTACOMMAND:x\nGOTOX:top\n").unwrap();
        assert!(cmds.is_empty());
        // A genuinely malformed field still errors instead of
        // being rescued into a different command.
        assert!(crate::mcr::parse_commands("Mouse:1:2").is_err());
        assert!(crate::mcr::parse_commands("Keyboard : keycode5x : KeyPress").is_err());
        // The canonical sacrificial form with its payload missing
        // is still an error, not an empty label.
        assert!(crate::mcr::parse_commands("GOTO :").is_err());
    }

    #[test]
    fn type_date_and_environment_separator_text_round_trips() {
        // Single-text-field commands emit their text raw in `to_line`,
        // so authored text containing the `" : "` field separator
        // (a `HH : mm` date format, a Unix env name with the
        // separator) must survive save/reload instead of truncating
        // at `fields[1]`. Plain lines parse exactly as before.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for line in [
            "TYPE DATE : HH : mm : ss",
            "TYPE DATE : yyyy-MM-dd",
            "TYPE ENVIRONMENT : MY : VAR",
            "TYPE ENVIRONMENT : PATH",
            "TYPE ENVIRONMENT : ",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
    }

    #[test]
    fn set_and_if_clipboard_separator_text_not_truncated() {
        // SET CLIPBOARD's stored text and IF CLIPBOARD's compared
        // text are middle fields, so a raw `" : "` inside the text
        // (hand-edited/pasted macro text, where the escaped
        // `" :: "` form was not used) used to truncate the text at
        // the first separator and shift the flag/compare tail into
        // the wrong fields: the macro stored/compared a shorter
        // value than the file says. The same shift hit the
        // writer's own output for a text ending in `" :"` with a
        // non-default tail (`SET CLIPBOARD : a : : 0 : note`
        // reloaded as text `a`, its colon and flag swallowed into
        // one field). When the
        // positional tail does not look like the flag/compare
        // tail, anchor to the real tail and re-join the text, like
        // the REPEAT prompt anchoring; canonical and short forms
        // parse exactly as before.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        // Raw separator in the stored/compared text, with and
        // without an explicit tail.
        assert_eq!(
            round_trip("SET CLIPBOARD : hello : world"),
            "SET CLIPBOARD : hello :: world : 0 : \
             Please enter the text to store in clipboard:"
        );
        assert_eq!(
            round_trip("SET CLIPBOARD : hello : world : 0 : note"),
            "SET CLIPBOARD : hello :: world : 0 : note"
        );
        assert_eq!(
            round_trip("IF CLIPBOARD EQUALS : hello : world"),
            "IF CLIPBOARD EQUALS : hello :: world : 0 : 0"
        );
        assert_eq!(
            round_trip("IF CLIPBOARD EQUALS : hello : world : 1 : 2"),
            "IF CLIPBOARD EQUALS : hello :: world : 1 : 2"
        );
        // The writer's own line for a text ending in `" :"` with a
        // non-default tail is a fixed point.
        for line in [
            "SET CLIPBOARD : a : : 0 : note",
            "IF CLIPBOARD EQUALS : a : : 1 : 2",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
        // Canonical, short, and extra-trailing-field forms are
        // unchanged.
        for line in [
            "SET CLIPBOARD : x : 0 : Enter : value : now",
            "IF CLIPBOARD EQUALS : a :: b : 1 : 2",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
        // Short forms keep their positional reading and expand to
        // the canonical tail on save, as before.
        assert_eq!(
            round_trip("SET CLIPBOARD : text : 0"),
            "SET CLIPBOARD : text : 0 : \
             Please enter the text to store in clipboard:"
        );
        assert_eq!(
            round_trip("SET CLIPBOARD : text"),
            "SET CLIPBOARD : text : 0 : \
             Please enter the text to store in clipboard:"
        );
        assert_eq!(
            round_trip("IF CLIPBOARD EQUALS : x : 1"),
            "IF CLIPBOARD EQUALS : x : 1 : 0"
        );
        assert_eq!(
            round_trip("IF CLIPBOARD EQUALS : x : 0 : 0 : extra"),
            "IF CLIPBOARD EQUALS : x : 0 : 0"
        );
    }

    #[test]
    fn type_text_and_set_clipboard_prompt_separator_text_not_truncated() {
        // TYPE TEXT is a single-text-field command and SET
        // CLIPBOARD's prompt text is its last field, so authored
        // text containing the raw `" : "` separator (hand-edited or
        // pasted macro text) must not be silently cut at the first
        // separator: everything after it was dropped, so the macro
        // typed/shown a shorter text than the file says. The
        // escaped canonical form (`" :: "`) and plain lines parse
        // exactly as before, and the re-serialized line re-parses
        // to itself.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        // Raw separator in TYPE TEXT: preserved, re-serialized in
        // the escaped canonical form.
        assert_eq!(
            round_trip("TYPE TEXT : hello : world"),
            "TYPE TEXT : hello :: world"
        );
        assert_eq!(
            round_trip("TYPE TEXT : a : b : c"),
            "TYPE TEXT : a :: b :: c"
        );
        // Escaped and plain forms are unchanged.
        assert_eq!(
            round_trip("TYPE TEXT : hello :: world"),
            "TYPE TEXT : hello :: world"
        );
        assert_eq!(round_trip("TYPE TEXT : plain"), "TYPE TEXT : plain");
        // Raw separators in the trailing prompt text: preserved
        // verbatim (the prompt field is emitted raw).
        for line in [
            "SET CLIPBOARD : x : 0 : Enter : value : now",
            "SET CLIPBOARD : x : 0 : note",
            "SET CLIPBOARD : x : 0 : ",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
        // The canonical TYPE TEXT line is a fixed point.
        let canonical = round_trip("TYPE TEXT : hello : world");
        assert_eq!(round_trip(&canonical), canonical);
    }

    #[test]
    fn single_text_field_separator_text_not_truncated() {
        // MESSAGE BOX / IF MESSAGE are escaped single-text-field
        // commands and RUN CSHARP's code is its only field, like
        // TYPE TEXT: authored text containing the raw " : "
        // separator (hand-edited/pasted macro text) must not be
        // silently cut at the first separator. The escaped
        // canonical form and plain lines parse exactly as before.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        assert_eq!(
            round_trip("MESSAGE BOX : hello : world"),
            "MESSAGE BOX : hello :: world"
        );
        assert_eq!(
            round_trip("IF MESSAGE : continue : yes?"),
            "IF MESSAGE : continue :: yes?"
        );
        // Escaped and plain forms are unchanged.
        assert_eq!(
            round_trip("MESSAGE BOX : hello :: world"),
            "MESSAGE BOX : hello :: world"
        );
        assert_eq!(round_trip("IF MESSAGE : plain"), "IF MESSAGE : plain");
        // IF CLIPBOARD's compared text is a MIDDLE field: the
        // canonical form escapes it ("a : b" stored as "a :: b")
        // and the flag fields stay in place; a raw separator
        // anchors to the tail instead (see
        // `set_and_if_clipboard_separator_text_not_truncated`).
        assert_eq!(
            round_trip("IF CLIPBOARD EQUALS : a :: b : 1 : 2"),
            "IF CLIPBOARD EQUALS : a :: b : 1 : 2"
        );
        // Code is emitted raw (only line breaks escape), so a
        // spaced ternary colon survives verbatim.
        for line in [
            "RUN CSHARP : var x = ok ? 1 : 2;",
            "RUN CSHARP : var s = \"a :: b\";",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
    }

    #[test]
    fn raw_single_field_and_repeat_prompt_separator_text_not_truncated() {
        // GOTO / PLAY MACRO / IF FILE EXISTS emit their only text
        // field raw, and LABEL keeps the full payload after its
        // prefix — so a label, macro filename or checked filename
        // containing the raw `" : "` separator must survive
        // save/reload instead of truncating at `fields[1]` (a GOTO
        // then jumped nowhere, PLAY MACRO / IF FILE EXISTS named a
        // different file). REPEAT likewise emits its prompt text
        // raw between fixed fields, so a separator inside the
        // prompt shifted the random flag/upper limit into the
        // wrong fields. Plain and short forms parse as before.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for line in [
            "GOTO : step : one",
            "GOTO : plain",
            "PLAY MACRO : my : macro.mcr",
            "PLAY MACRO : plain.mcr",
            "IF FILE EXISTS : report : final.txt",
            "IF FILE EXISTS : plain.txt",
            // Prompt separator: random flag/upper stay the last
            // two fields, prompt re-joins in the middle. (Count
            // is 0 with random on: the mode setter zeroes it, so
            // that is the writer's canonical form.)
            "REPEAT : 0 : 0 : 0 : How many : please : 1 : 9",
            "REPEAT : 4 : 0 : 0 : a : b : c : 0 : 0",
            // Canonical 7-field form unchanged.
            "REPEAT : 0 : 0 : 0 : How many : 1 : 9",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
        // Guarded 6-field form: random stays off (both random
        // fields are read only past 6 fields), writer emits all 7.
        assert_eq!(
            round_trip("REPEAT : 5 : 0 : 0 : p : 1"),
            "REPEAT : 5 : 0 : 0 : p : 0 : 0"
        );
    }

    #[test]
    fn misc_last_field_separator_text_not_truncated() {
        // DELETE FILE / OPEN WEBSITE / RASCONNECT emit their only
        // text field raw and COPY FILE emits its destination raw
        // as the last field, like GOTO / PLAY MACRO / IF FILE
        // EXISTS: a value containing the raw `" : "` separator
        // (a Unix path such as `/tmp/report : final.txt`, a
        // hand-edited macro line) must survive save/reload
        // instead of truncating at the first separator — DELETE
        // FILE otherwise deletes the truncated namesake, COPY
        // FILE writes to the truncated destination. Plain and
        // trailing-colon forms parse exactly as before.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for line in [
            "DELETE FILE : /tmp/report : final.txt",
            "DELETE FILE : plain.txt",
            "OPEN WEBSITE : https://example.com/?q=a : b",
            "RASCONNECT : office : vpn",
            "COPY FILE : from.txt : /tmp/report : final.txt",
            "COPY FILE : from.txt : plain.txt",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
            assert_eq!(round_trip(&round_trip(line)), line, "`{line}`");
        }
    }

    #[test]
    fn raw_text_fields_trailing_colon_and_padding_survive_save_reload() {
        // Every free-text field outside the escaped TYPE TEXT /
        // MESSAGE BOX / IF MESSAGE / clipboard-text family: a
        // trailing " :" or lone ":" used to be eaten by the
        // loader's trailing-strip (the row vanished for ":") and
        // the dialogs refused those spellings. Raw last fields now
        // write a sacrificial " :" the strip consumes; re-joined
        // last fields also carry an interior " : " verbatim;
        // LABEL/COMMENT prefix payloads were always exact. Each
        // canonical line below must parse to exactly one command
        // and re-serialize byte-identically (twice).
        fn round_trip(line: &str) -> String {
            let cmds = crate::mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        }
        // Canonical writer spelling of a raw last-field value.
        fn canon(value: &str) -> String {
            if value == ":" || value.ends_with(" :") {
                format!("{value} :")
            } else {
                value.to_string()
            }
        }
        // Re-joined raw last fields: every spelling is exact,
        // including literal " :: " / "{#crlf#}" (raw, not escapes)
        // and leading/trailing padding.
        for kw in [
            "GOTO",
            "PLAY MACRO",
            "IF FILE EXISTS",
            "TYPE DATE",
            "TYPE ENVIRONMENT",
        ] {
            for value in [
                ":",
                "a :",
                "a : b",
                "a : : b",
                "a :: b",
                "x{#crlf#}y",
                " pad ",
                "a : ",
            ] {
                let line = format!("{kw} : {}", canon(value));
                assert_eq!(round_trip(&line), line, "`{line}`");
                assert_eq!(round_trip(&round_trip(&line)), line, "`{line}`");
            }
        }
        // The misc family's raw last fields re-join their tail
        // too (see `misc_last_field_separator_text_not_truncated`),
        // so interior separators are exact alongside the
        // sacrificial-suffix tail shapes.
        for kw in ["DELETE FILE", "OPEN WEBSITE", "RASCONNECT"] {
            for value in [":", "a :", "a : b", "a :: b", "x{#crlf#}y", " pad "] {
                let line = format!("{kw} : {}", canon(value));
                assert_eq!(round_trip(&line), line, "`{line}`");
            }
        }
        for value in [":", "a :", "a : b", "a :: b", " pad "] {
            let line = format!("COPY FILE : from.txt : {}", canon(value));
            assert_eq!(round_trip(&line), line, "`{line}`");
            // SET CLIPBOARD prompt text is a re-joined raw last
            // field, so an interior separator is exact there too.
            // Prompt flag 0: enabling prompt clears text (preserved quirk)
            let line = format!("SET CLIPBOARD : x : 0 : {}", canon(value));
            assert_eq!(round_trip(&line), line, "`{line}`");
        }
        let line = "SET CLIPBOARD : x : 0 : Enter : value : :";
        assert_eq!(round_trip(line), line);
        // RUN CSHARP: re-joined, " :: " literal, line breaks via
        // "{#crlf#}", trailing " :" carried by the suffix. (A
        // literal "{#crlf#}" in code loads as a line break — the
        // dialog refuses that spelling.)
        for line in [
            "RUN CSHARP : var x = a ? 1 : 2;",
            "RUN CSHARP : a :: b",
            "RUN CSHARP : code : :",
            "RUN CSHARP : line1{#crlf#}line2 : :",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
        // LABEL / COMMENT prefix payloads: verbatim, no suffix.
        for kw in ["LABEL", "COMMENT"] {
            for value in [":", "a :", "a : b", "a :: b", "x{#crlf#}y", " pad "] {
                let line = format!("{kw} : {value}");
                assert_eq!(round_trip(&line), line, "`{line}`");
            }
        }
        // Middle fields that already round-trip: REPEAT prompt
        // (anchored re-join) interior/lone, OPEN FILE lone colons,
        // caption lone ":" and literal "{#crlf#}" (not special in
        // titles), caption interior " : " via the " :: " escape.
        for line in [
            "REPEAT : 0 : 1 : 0 : How many : times? : 0 : 0",
            "REPEAT : 0 : 1 : 0 : : : 0 : 0",
            "OPEN FILE : : : : : 0",
            "COPY FILE : : : to.txt",
            "WAIT FOR : : : appear : 0 : 0",
            "WAIT FOR : a :: b : appear : 0 : 0",
            "WAIT FOR : x{#crlf#}y : appear : 0 : 0",
            "IF WINDOW EXISTS : a :: b : 0",
            "IF PROCESS EXISTS : : : 0",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
    }

    #[test]
    fn last_field_colon_with_ignorable_tail_survives_save_reload() {
        // The loader's trailing-" :" strip is culture-sensitive:
        // collation-ignorable chars (zero-width space, soft hyphen,
        // BOM, ...) are skipped, so a last-field value ending in
        // " :" plus an ignorable — or with the ignorable between
        // the space and the colon — still strips, eating the last
        // two UTF-16 units of the value (a lone ":\u{200B}" made
        // the whole command vanish). The writer only appended its
        // sacrificial " :" for the literal spellings, so these
        // dialog-accepted values (a pasted TYPE TEXT tail, a path
        // or label ending in a zero-width space) silently changed
        // on save/reload. The canonical writer spelling below
        // carries the suffix; each line must re-serialize
        // byte-identically, twice.
        fn round_trip(line: &str) -> String {
            let cmds = crate::mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        }
        for kw in ["PLAY MACRO", "GOTO", "DELETE FILE", "TYPE TEXT"] {
            for value in [
                ":\u{200B}",
                "a :\u{200B}",
                "a \u{200B}:",
                "\u{200B}:",
                "a :\u{AD}\u{200B}",
                "a :\u{FEFF}",
            ] {
                let line = format!("{kw} : {value} :");
                assert_eq!(round_trip(&line), line, "`{line}`");
                assert_eq!(round_trip(&round_trip(&line)), line, "`{line}`");
            }
        }
        // Middle/last fields behind a fixed tail use the same
        // writer: COPY FILE destination and SET CLIPBOARD prompt.
        for line in [
            "COPY FILE : from.txt : a :\u{200B} :",
            "SET CLIPBOARD : x : 0 : a :\u{200B} :",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
        // Neighbours that never triggered the strip stay
        // suffix-free and exact: an ignorable tail without the
        // colon, and a trailing space after the ignorable.
        for line in [
            "PLAY MACRO : a\u{200B}",
            "PLAY MACRO : \u{200B}",
            "TYPE TEXT : a :\u{200B} ",
            "OPEN FILE : a :\u{200B} : args : 0",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
    }

    #[test]
    fn i64_count_fields_saturate_instead_of_aborting_load() {
        // REPEAT count / random upper limit and IF ITERATION are
        // stored as i64: a syntactically valid integer past that
        // range saturates (and then round-trips stably), instead
        // of failing the whole file.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        // A huge upper limit in the canonical position saturates
        // and then round-trips stably.
        let saturated = round_trip("REPEAT : 3 : 0 : 0 :  : 0 : 99999999999999999999");
        assert_eq!(
            saturated,
            format!("REPEAT : 3 : 0 : 0 :  : 0 : {}", i64::MAX)
        );
        assert_eq!(round_trip(&saturated), saturated);
        // Extra trailing fields after a complete canonical tail
        // are ignored, not reinterpreted as the flag/upper pair:
        // neither a huge trailing number nor junk extras may
        // abort the load or move the real upper limit.
        assert_eq!(
            round_trip("REPEAT : 3 : 0 : 0 :  : 0 : 0 : 99999999999999999999"),
            "REPEAT : 3 : 0 : 0 :  : 0 : 0"
        );
        assert_eq!(
            round_trip("REPEAT : 5 : 0 : 0 :  : 0 : 0 : extra1 : extra2"),
            "REPEAT : 5 : 0 : 0 :  : 0 : 0"
        );
        // A separator inside the prompt still anchors the real
        // flag/upper pair to the last two fields.
        assert_eq!(
            round_trip("REPEAT : 0 : 0 : 0 : How many : please : 1 : 9"),
            "REPEAT : 0 : 0 : 0 : How many : please : 1 : 9"
        );
        // Count and iteration saturate the same way, both signs;
        // values past i32 but inside i64 are kept exactly.
        assert_eq!(
            round_trip("REPEAT : 99999999999999999999 : 0 : 0 : p : 0 : 0"),
            format!("REPEAT : {} : 0 : 0 : p : 0 : 0", i64::MAX)
        );
        assert_eq!(
            round_trip("REPEAT : -99999999999999999999 : 0 : 0 : p : 0 : 0"),
            format!("REPEAT : {} : 0 : 0 : p : 0 : 0", i64::MIN)
        );
        assert_eq!(
            round_trip("REPEAT : 2147483648 : 0 : 0 : p : 0 : 0"),
            "REPEAT : 2147483648 : 0 : 0 : p : 0 : 0"
        );
        assert_eq!(
            round_trip("IF ITERATION EQUALS : 99999999999999999999 : 1"),
            format!("IF ITERATION EQUALS : {} : 1", i64::MAX)
        );
        // Malformed counts are still load errors, not clamps.
        assert!(crate::mcr::parse_commands("REPEAT : ++5 : 0 : 0 : p : 0 : 0").is_err());
        // The i32/u32-stored fields keep the strict behaviour:
        // overflow there is a load error naming the line, never a
        // silent clamp, wrap, or dropped command.
        for line in [
            "DELAY : 2147483648",
            "DELAY : -2147483649",
            "Mouse : 2147483648 : 0 : Click",
            "INCREMENT CLIPBOARD : 99999999999999999999",
            "SHUTDOWN : 2147483648",
            "FIND PIXEL : 4294967296 : 1 : 0",
            "IF PIXEL COLOR EQUALS : 10 : 20 : -1 : 0",
            "MOVE WINDOW : t : 0 : 0 : 2147483648 : 0 : 10 : 10",
        ] {
            assert!(
                crate::mcr::parse_commands(line).is_err(),
                "expected load error for `{line}`"
            );
        }
    }

    #[test]
    fn repeat_prompt_tail_mimicking_canonical_tail_resolves_positionally() {
        // The one prompt/tail ambiguity the format cannot resolve:
        // a raw prompt whose first separator is followed by a
        // flag-like segment (and then an integer, or the written
        // random flag itself) is indistinguishable from a
        // canonical tail plus trailing extra fields. The loader
        // deliberately keeps the positional reading (extra
        // trailing fields are ignored, as pinned above), so such
        // a line loads with the prompt cut at the separator and
        // the random pair read from the prompt tail. The edit
        // dialog refuses to create these spellings; near-miss
        // prompts whose tail cannot mimic the pair anchor to the
        // last two fields and round-trip exactly.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        // Prompt mode, prompt "How many : 1", random off: loads
        // as prompt "How many" with random on, upper 0.
        assert_eq!(
            round_trip("REPEAT : 0 : 1 : 0 : How many : 1 : 0 : 0"),
            "REPEAT : 0 : 1 : 0 : How many : 1 : 0"
        );
        // Random mode, prompt "x : 0", upper 9: loads as prompt
        // "x" with random off, upper 1.
        assert_eq!(
            round_trip("REPEAT : 0 : 0 : 0 : x : 0 : 1 : 9"),
            "REPEAT : 0 : 0 : 0 : x : 0 : 1"
        );
        // Near misses anchor and round-trip byte-identically.
        for line in [
            "REPEAT : 0 : 1 : 0 : x : 2 : 0 : 0",
            "REPEAT : 0 : 1 : 0 : x : 1 : y : 0 : 0",
            "REPEAT : 0 : 1 : 0 : x : y : 1 : 5 : 0 : 0",
        ] {
            assert_eq!(round_trip(line), line, "`{line}`");
        }
    }

    #[test]
    fn keyboard_displayed_and_common_key_aliases_round_trip() {
        // Menu labels (`PgUp`/`PgDn`/`Ins`/`Del`), hotkey-capture
        // names (`Backspace`/`CapsLock`/`ScrollLock`) and common
        // spellings (`Esc`, `Spacebar`, bare modifiers) used to load
        // as key 0 and re-save with the intent destroyed. They now
        // parse to the intended key and serialize in the canonical
        // spelling, which is a fixed point.
        for (name, vk) in [
            ("PgUp", 33),
            ("PgDn", 34),
            ("Ins", 45),
            ("Del", 46),
            ("Backspace", 8),
            ("CapsLock", 20),
            ("ScrollLock", 145),
            ("Esc", 27),
            ("Spacebar", 32),
            ("Shift", 16),
            ("Control", 17),
            ("Ctrl", 17),
            ("Alt", 18),
            // Case and padding around the field are tolerated, as
            // with the table names.
            (" pgup ", 33),
            ("BACKSPACE", 8),
        ] {
            assert_eq!(key_code_strict(name), Ok(vk), "{name}");
        }
        let round_trip = |line: &str| -> String {
            let cmds = crate::mcr::parse_commands(line).unwrap();
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        assert_eq!(
            round_trip("Keyboard : PgUp : KeyPress"),
            "Keyboard : PageUP : KeyPress"
        );
        assert_eq!(
            round_trip("Keyboard : Del : KeyDown"),
            "Keyboard : Delete : KeyDown"
        );
        assert_eq!(
            round_trip("Keyboard : Backspace : KeyPress"),
            "Keyboard : Back : KeyPress"
        );
        assert_eq!(
            round_trip("Keyboard : CapsLock : KeyPress"),
            "Keyboard : Capital : KeyPress"
        );
        // Genuinely unknown names still load as key 0, as the
        // fixture corpus pins; `none` is that spelling on purpose.
        assert_eq!(key_code_strict("ZZZ_UNKNOWN_KEY"), Ok(0));
        assert_eq!(key_code_strict("none"), Ok(0));
        // The unbound spelling loads as key 0 in any case (the
        // hotkey surfaces display "None") and re-saves canonically,
        // matching the dialog and `--abortkey`/`--pausekey`.
        for name in ["None", "NONE", "nOnE"] {
            assert_eq!(key_code_strict(name), Ok(0), "{name}");
            assert_eq!(
                round_trip(&format!("Keyboard : {name} : KeyPress")),
                "Keyboard : none : KeyPress",
                "{name}"
            );
        }
        assert_eq!(key_code_strict("keycode65"), Ok(65));
    }

    #[test]
    fn wait_for_user_any_input_keeps_dormant_resume_chord() {
        // Switching a WAIT FOR USER from hotkey mode to
        // wait-for-any-input keeps the stored resume chord in the
        // command (the edit-dialog apply guard) and `to_line`
        // writes it (`WAIT FOR USER : 120 : 4 : 1 : 5000` = F9 +
        // Shift, dormant). Reloading must keep that chord, or
        // switching back to hotkey mode after reopening the macro
        // silently resumes on the X + Alt+Ctrl default instead of
        // the chord the user configured. Garbage or missing
        // key/modifier fields in any-input mode keep the defaults
        // (the pinned hand-edited-line leniency), and hotkey mode
        // parses exactly as before.
        let round_trip = |line: &str| -> String {
            let cmds = crate::mcr::parse_commands(line).unwrap();
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        assert_eq!(
            round_trip("WAIT FOR USER : 120 : 4 : 1 : 5000"),
            "WAIT FOR USER : 120 : 4 : 1 : 5000"
        );
        // A dormant empty chord and stray modifier bits are stored
        // values too, like in hotkey mode.
        assert_eq!(
            round_trip("WAIT FOR USER : 0 : 999 : 1 : 0"),
            "WAIT FOR USER : 0 : 999 : 1 : 0"
        );
        // Garbage in either field keeps BOTH defaults; a missing
        // timeout still loads.
        assert_eq!(
            round_trip("WAIT FOR USER : garbage : 4 : 1 : 5000"),
            "WAIT FOR USER : 88 : 3 : 1 : 5000"
        );
        assert_eq!(
            round_trip("WAIT FOR USER : 120 : garbage : 1 : 5000"),
            "WAIT FOR USER : 88 : 3 : 1 : 5000"
        );
        assert_eq!(
            round_trip("WAIT FOR USER : 120 : 4 : 1"),
            "WAIT FOR USER : 120 : 4 : 1 : 0"
        );
        // Hotkey mode unchanged, including its parse errors.
        assert_eq!(
            round_trip("WAIT FOR USER : 120 : 4 : 0 : 5000"),
            "WAIT FOR USER : 120 : 4 : 0 : 5000"
        );
        assert!(crate::mcr::parse_commands("WAIT FOR USER : garbage : 4 : 0 : 5000").is_err());
    }

    #[test]
    fn wait_for_user_canonical_key_and_modifier_names_load() {
        // The canonical line stores the resume chord as two
        // numbers (`WAIT FOR USER : 81 : 2 : 0 : 5000`), but
        // every surface the user sees names both halves — the
        // command list shows `Ctrl+Q`, the Keyboard command
        // takes the key name, and the settings store and the
        // compile CLI take modifier names — so a hand-authored
        // canonical line naming either half aborted the whole
        // load on `int.Parse`, and in wait-for-any-input mode
        // the named dormant chord silently reset to the
        // X + Alt+Ctrl default. Name spellings load as the
        // numbers they denote and re-save canonically; numeric
        // fields keep their exact reading (`5` is VK 5, not
        // the D5 digit key), and unknown or contradictory
        // names keep the existing error / both-defaults
        // behaviour.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for (line, expected) in [
            (
                "WAIT FOR USER : Q : Ctrl : 0 : 5000",
                "WAIT FOR USER : 81 : 2 : 0 : 5000",
            ),
            (
                "WAIT FOR USER : F9 : Shift+Ctrl : 0 : 100",
                "WAIT FOR USER : 120 : 6 : 0 : 100",
            ),
            (
                "WAIT FOR USER : PageUp : none : 0 : 0",
                "WAIT FOR USER : 33 : 0 : 0 : 0",
            ),
            (
                "WAIT FOR USER : none : Alt : 0 : 250",
                "WAIT FOR USER : 0 : 1 : 0 : 250",
            ),
            (
                "WAIT FOR USER : KeyCode65 : control : 0 : 0",
                "WAIT FOR USER : 65 : 2 : 0 : 0",
            ),
            (
                "WAIT FOR USER :  q  :  ctrl+alt  : 0 : 5000",
                "WAIT FOR USER : 81 : 3 : 0 : 5000",
            ),
            // The dormant chord in wait-for-any-input mode.
            (
                "WAIT FOR USER : F9 : Shift : 1 : 5000",
                "WAIT FOR USER : 120 : 4 : 1 : 5000",
            ),
            // Garbage in either dormant field keeps BOTH defaults.
            (
                "WAIT FOR USER : F9 : Banana : 1 : 5000",
                "WAIT FOR USER : 88 : 3 : 1 : 5000",
            ),
            (
                "WAIT FOR USER : Banana : Ctrl : 1 : 5000",
                "WAIT FOR USER : 88 : 3 : 1 : 5000",
            ),
            // Numeric fields are untouched, stray bits included.
            (
                "WAIT FOR USER : 5 : 999 : 0 : 0",
                "WAIT FOR USER : 5 : 999 : 0 : 0",
            ),
            // Truncated canonical forms load like their numeric
            // twins instead of being read as describe columns
            // with a garbage timeout.
            (
                "WAIT FOR USER : Q : Ctrl : 0",
                "WAIT FOR USER : 81 : 2 : 0 : 0",
            ),
            ("WAIT FOR USER : Q : Ctrl", "WAIT FOR USER : 81 : 2 : 0 : 0"),
        ] {
            assert_eq!(round_trip(line), expected, "`{line}`");
        }
        for line in [
            "WAIT FOR USER : Banana : Ctrl : 0 : 5000",
            "WAIT FOR USER : Q : Ctrl+Banana : 0 : 5000",
            "WAIT FOR USER : Q : None+Ctrl : 0 : 5000",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "`{line}`");
        }
    }

    #[test]
    fn describe_detail_columns_of_wait_for_user_load() {
        // The command list shows WAIT FOR USER as the resume
        // chord (or `any`) plus the timeout (`WAIT FOR USER |
        // Ctrl+Alt+X | 5000`), while the file line is numeric
        // (`WAIT FOR USER : 88 : 3 : 0 : 5000`). A hand-authored
        // line copying the displayed columns aborted the whole
        // load on `int.Parse("Ctrl+Alt+X")` (likewise `any`).
        // The displayed form loads as the same command and
        // re-saves canonically; a purely numeric first field
        // keeps its canonical reading, so a truncated canonical
        // line (`5 : 5000` = key 5, modifiers 5000) is not
        // reinterpreted as the digit key the list would show.
        let cases = [
            (
                "WAIT FOR USER : Ctrl+Alt+X : 5000",
                "WAIT FOR USER : 88 : 3 : 0 : 5000",
            ),
            (
                "WAIT FOR USER : Shift+Ctrl+Alt+Windows+P : 0",
                "WAIT FOR USER : 80 : 15 : 0 : 0",
            ),
            (
                "wait for user : any : 2500",
                "WAIT FOR USER : 88 : 3 : 1 : 2500",
            ),
            (
                "WAIT FOR USER : F9 : 100",
                "WAIT FOR USER : 120 : 0 : 0 : 100",
            ),
            (
                "WAIT FOR USER : Shift+Ctrl+1 : -500",
                "WAIT FOR USER : 49 : 6 : 0 : 500",
            ),
            (
                "WAIT FOR USER : PageUp : 0 : ",
                "WAIT FOR USER : 33 : 0 : 0 : 0",
            ),
            ("WAIT FOR USER : None : 0", "WAIT FOR USER : 0 : 0 : 0 : 0"),
            (
                "WAIT FOR USER : 120 : 4 : 0 : 5000",
                "WAIT FOR USER : 120 : 4 : 0 : 5000",
            ),
            (
                "WAIT FOR USER : 5 : 5000",
                "WAIT FOR USER : 5 : 5000 : 0 : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
        // Unknown chords/keys and a malformed timeout still
        // abort, exactly as garbage canonical fields do.
        for line in [
            "WAIT FOR USER : Ctrl+Banana : 5000",
            "WAIT FOR USER : Banana : 5000",
            "WAIT FOR USER : any : garbage",
            "WAIT FOR USER : Ctrl+Alt+X : garbage",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "{line}");
        }
    }

    #[test]
    fn blank_second_column_and_unnamed_vk_describe_copies_load() {
        // COPY FILE / OPEN FILE show two text columns (source +
        // destination, filename + arguments). When the second
        // column is blank the copied row carries nothing after
        // the first column — the trailing blank is invisible —
        // and when both are blank it is the bare name. The
        // OPEN FILE form already loaded (missing arguments
        // default empty), but COPY FILE aborted the whole load
        // on the missing destination field, as did both bare
        // names, even though the same states written canonically
        // (`COPY FILE : from.txt : `, `OPEN FILE : tool.exe :  : 0`)
        // load. Likewise a WAIT FOR USER resume key with no
        // `Keys` member name displays as the modifier prefix
        // alone (`Ctrl+Alt+`, or blank with no modifiers) plus
        // the timeout; copying that aborted on the empty key
        // part. The unnamed key itself is not recoverable from
        // the display, so it loads as the unbound key 0 — the
        // same reading the displayed `None` already gets —
        // keeping the modifiers, hotkey mode and timeout.
        let cases = [
            // Blank second column: only the first column copied.
            ("COPY FILE : from.txt", "COPY FILE : from.txt : "),
            ("COPY FILE : from.txt :", "COPY FILE : from.txt : "),
            ("copy file : from.txt", "COPY FILE : from.txt : "),
            ("OPEN FILE : tool.exe", "OPEN FILE : tool.exe :  : 0"),
            // The untrimmed copies already loaded; pin them.
            ("COPY FILE : from.txt : ", "COPY FILE : from.txt : "),
            ("OPEN FILE : tool.exe : ", "OPEN FILE : tool.exe :  : 0"),
            // Both columns blank: the bare displayed name.
            ("COPY FILE", "COPY FILE :  : "),
            ("OPEN FILE", "OPEN FILE :  :  : 0"),
            // Unnamed resume key: modifier prefix alone / blank.
            (
                "WAIT FOR USER : Ctrl+Alt+ : 5000",
                "WAIT FOR USER : 0 : 3 : 0 : 5000",
            ),
            (
                "WAIT FOR USER : Shift+Ctrl+Alt+Windows+ : 100",
                "WAIT FOR USER : 0 : 15 : 0 : 100",
            ),
            (
                "WAIT FOR USER :  : 2500",
                "WAIT FOR USER : 0 : 0 : 0 : 2500",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
            let reloaded = crate::mcr::parse_commands(canonical)
                .unwrap_or_else(|e| panic!("reparse `{canonical}`: {e}"));
            assert_eq!(reloaded[0].lock().unwrap().to_line(), canonical);
        }
        // Malformed neighbours keep their parse errors: an
        // unknown key/modifier part, an empty part that is not
        // the trailing unnamed key, a malformed timeout, and a
        // separator with its payload missing (not the bare row).
        for line in [
            "WAIT FOR USER : Ctrl+Banana : 5000",
            "WAIT FOR USER : Ctrl++X : 5000",
            "WAIT FOR USER : Ctrl+Alt+ : garbage",
            "COPY FILE :",
            "OPEN FILE :",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "{line}");
        }
    }

    #[test]
    fn describe_detail_columns_of_pixel_move_and_wait_process_load() {
        // The last `describe()` detail columns that were not
        // loadable spellings: FIND PIXEL / IF PIXEL FOUND /
        // IF PIXEL COLOR show only the colour as zero-padded
        // hex (`FF0000`), MOVE WINDOW shows the caption plus
        // the rect (`10 : 20 : 800 : 600`, no regex flag or
        // state), and WAIT FOR PROCESS shows only the process
        // name. Copying those columns into a `.mcr` aborted
        // the whole load (unguarded field reads past the end).
        // None of these shapes can be a valid canonical line —
        // each is short of a field the canonical parse reads
        // unguarded — so they load with the defaults for the
        // unshown fields and re-save canonically.
        let cases = [
            (
                "FIND PIXEL : FF0000",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            // All-digit hex: the sole field is the displayed
            // zero-padded spelling, not a decimal colour (a
            // decimal sole field is a truncated canonical line
            // and still errors below).
            (
                "FIND PIXEL : 123456",
                "FIND PIXEL : 1193046 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "find pixel : 00ff00",
                "FIND PIXEL : 65280 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "IF PIXEL FOUND : 0000FF",
                "IF PIXEL FOUND : 255 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "IF PIXEL COLOR : FF0000",
                "IF PIXEL COLOR EQUALS : 0 : 0 : 16711680 : 0",
            ),
            (
                "MOVE WINDOW : Notepad : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 0 : 0 : 10 : 20 : 800 : 600",
            ),
            (
                "MOVE WINDOW : Notepad : -5 : -6 : 0 : 0",
                "MOVE WINDOW : Notepad : 0 : 0 : -5 : -6 : 0 : 0",
            ),
            // A caption itself containing `" : "` splits the
            // copied columns into extra fields: the seven-field
            // shape shifted the rect into the flag/state slots
            // and aborted on the missing rect tail, and the
            // eight-field shape aborted on the caption segment
            // read as the state. Neither has a valid canonical
            // reading, so the caption re-joins before the rect.
            (
                "MOVE WINDOW : Settings : General : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Settings :: General : 0 : 0 : 10 : 20 : 800 : 600",
            ),
            (
                "MOVE WINDOW : a : b : c : -5 : -6 : 0 : 0",
                "MOVE WINDOW : a :: b :: c : 0 : 0 : -5 : -6 : 0 : 0",
            ),
            // A canonical line whose flag field is garbage
            // still loads positionally (flag off) instead of
            // being re-read as a separator-bearing caption:
            // the rescue only fires when the canonical parse
            // itself fails.
            (
                "MOVE WINDOW : Notepad : x : 1 : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 0 : 1 : 10 : 20 : 800 : 600",
            ),
            (
                "WAIT FOR PROCESS : notepad",
                "WAIT FOR PROCESS : notepad : appear : 0 : 0",
            ),
            // Canonical lines keep their exact reading.
            (
                "FIND PIXEL : 16711680 : 1 : 0 : 0 : 0 : 0 : 0",
                "FIND PIXEL : 16711680 : 1 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "MOVE WINDOW : Notepad : 1 : 1 : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 1 : 1 : 10 : 20 : 800 : 600",
            ),
            (
                "WAIT FOR PROCESS : notepad : disappear : 5000 : 1",
                "WAIT FOR PROCESS : notepad : disappear : 5000 : 1",
            ),
            // A padded-colon canonical tail still loads
            // through the flexible-separator rescue, not as a
            // name-only wait for a colon-bearing name.
            (
                "WAIT FOR PROCESS : notepad :appear :100 :0",
                "WAIT FOR PROCESS : notepad : appear : 100 : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
        // Garbage and truncated canonical lines still abort:
        // a decimal sole colour field, a non-hex sole field,
        // an all-digit field past the displayed width (a
        // truncated decimal colour, ambiguous with hex), a
        // MOVE WINDOW rect short a field or carrying a
        // non-integer, and WAIT FOR WINDOW name-only (its
        // displayed columns include the mode, so name-only
        // stays the truncated-line error it always was).
        for line in [
            "FIND PIXEL : 255",
            "FIND PIXEL : GGGGGG",
            "FIND PIXEL : 1234567",
            "IF PIXEL FOUND : 255",
            "IF PIXEL COLOR : 255",
            "MOVE WINDOW : Notepad : 10 : 20 : 800",
            "MOVE WINDOW : Notepad : 10 : 20 : wide : 600",
            // A truncated canonical line (flag/state present,
            // rect short its height) is not a separator-bearing
            // caption, and neither is a copied caption whose
            // second segment is flag-like — both stay errors,
            // as does a non-integer rect tail behind a
            // separator-bearing caption and a garbage state
            // behind a proper flag.
            "MOVE WINDOW : Notepad : 0 : 0 : 10 : 20 : 800",
            "MOVE WINDOW : a : 1 : 10 : 20 : 800 : 600",
            "MOVE WINDOW : a : b : 10 : 20 : wide : 600",
            "MOVE WINDOW : Notepad : 0 : Fullscreen : 10 : 20 : 800 : 600",
            "WAIT FOR : Notepad",
            "WAIT FOR WINDOW : Notepad",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "{line}");
        }
    }

    #[test]
    fn sole_pixel_colour_accepts_every_dialog_hex_spelling() {
        // The colour-only form (the displayed columns, or a
        // hand-authored line naming just the colour) only
        // recognised exactly six hex digits, while the same
        // colour in canonical position loads in every dialog
        // spelling: `FIND PIXEL : 0xFF0000 : 0`, `... : FF : 0`
        // and `... : 00FF0000 : 0` all load, but dropping the
        // flag aborted the whole macro load. A sole field has
        // no valid canonical reading (the flag/coordinate tail
        // is read unguarded), and a `0x` prefix or a hex letter
        // makes the spelling unambiguous, so the sole form now
        // takes the same spellings at the same colour, with
        // the unshown fields at their defaults. All-digit
        // sole fields keep the exactly-six displayed reading
        // only — a shorter/longer one stays the truncated
        // decimal error it was.
        let cases = [
            (
                "FIND PIXEL : 0xFF0000",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "FIND PIXEL : 0X0000ff",
                "FIND PIXEL : 255 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            // Padded colour column, like the numeric fields.
            (
                "FIND PIXEL :  0xFF0000 ",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            // Short hex, as the dialog field takes it.
            (
                "FIND PIXEL : FF",
                "FIND PIXEL : 255 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "IF PIXEL FOUND : ff00",
                "IF PIXEL FOUND : 65280 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            // Long zero-padded hex past the displayed width.
            (
                "IF PIXEL FOUND : 00FF0000",
                "IF PIXEL FOUND : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "IF PIXEL FOUND : 0x123456",
                "IF PIXEL FOUND : 1193046 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "IF PIXEL COLOR : 0xFF0000",
                "IF PIXEL COLOR EQUALS : 0 : 0 : 16711680 : 0",
            ),
            // Trailing blank detail columns after the colour.
            (
                "IF PIXEL COLOR : 0xFF0000 :  : ",
                "IF PIXEL COLOR EQUALS : 0 : 0 : 16711680 : 0",
            ),
            (
                "IF PIXEL COLOR : FF : ",
                "IF PIXEL COLOR EQUALS : 0 : 0 : 255 : 0",
            ),
            // Canonical spellings keep their exact reading.
            (
                "FIND PIXEL : 0xFF0000 : 0",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "FIND PIXEL : 123456 : 0",
                "FIND PIXEL : 123456 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
            let reloaded = crate::mcr::parse_commands(canonical)
                .unwrap_or_else(|e| panic!("reparse `{canonical}`: {e}"));
            assert_eq!(reloaded[0].lock().unwrap().to_line(), canonical);
        }
        // Spellings the canonical colour field rejects stay
        // errors in sole position too: past `0xRRGGBB`, `#`,
        // a sign, a bare/garbage prefix, and all-digit fields
        // off the displayed width.
        for line in [
            "FIND PIXEL : 0x1000000",
            "FIND PIXEL : FFFFFFFF",
            "FIND PIXEL : #FF0000",
            "FIND PIXEL : -FF0000",
            "FIND PIXEL : 0x",
            "FIND PIXEL : 0xGGGGGG",
            "FIND PIXEL : 255",
            "IF PIXEL FOUND : 1234567",
            "IF PIXEL COLOR : 0xFF0000 : garbage",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "{line}");
        }
    }

    #[test]
    fn wait_describe_copy_with_separator_in_name_loads() {
        // WAIT FOR PROCESS shows only the process name and WAIT
        // FOR WINDOW shows the caption plus the mode. When the
        // name/caption itself contains `" : "`, copying those
        // columns into a `.mcr` split into extra fields and the
        // positional tail read a name segment as the mode:
        // unknown modes fall back to disappear, so an appear
        // wait silently flipped direction against a truncated
        // name instead of aborting. A copy whose positional
        // tail slots are not a canonical tail (mode word /
        // integer ms / 0-1 flag) now re-joins the name, with
        // the unshown tail at its defaults. A tail that is
        // canonical-shaped — including the fixture-pinned
        // unknown mode with a well-formed ms/flag tail, and a
        // tail with a single garbage slot — keeps its existing
        // reading, as does the anchored overlapping-separator
        // canonical form.
        let cases = [
            // Separator-bearing process names, 1-4 separators.
            (
                "WAIT FOR PROCESS : my : proc",
                "WAIT FOR PROCESS : my :: proc : appear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : a : b : c",
                "WAIT FOR PROCESS : a :: b :: c : appear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : a : b : c : d",
                "WAIT FOR PROCESS : a :: b :: c :: d : appear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : a : b : c : d : e",
                "WAIT FOR PROCESS : a :: b :: c :: d :: e : appear : 0 : 0",
            ),
            // Separator-bearing window captions plus the
            // displayed mode.
            (
                "WAIT FOR WINDOW : Settings : General : appear",
                "WAIT FOR : Settings :: General : appear : 0 : 0",
            ),
            (
                "WAIT FOR WINDOW : a : b : c : disappear",
                "WAIT FOR : a :: b :: c : disappear : 0 : 0",
            ),
            (
                "WAIT FOR WINDOW : a : b : c : d : appear",
                "WAIT FOR : a :: b :: c :: d : appear : 0 : 0",
            ),
            // Canonical readings kept: unknown mode with a
            // well-formed tail (fixture), truncated tails, a
            // single garbage slot, and the anchored
            // overlapping-separator caption.
            (
                "WAIT FOR PROCESS : proc : Gone : 0 : 0",
                "WAIT FOR PROCESS : proc : disappear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : proc : disappear",
                "WAIT FOR PROCESS : proc : disappear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : proc : appear : 5000",
                "WAIT FOR PROCESS : proc : appear : 5000 : 0",
            ),
            (
                "WAIT FOR PROCESS : proc : appear : soon : 0",
                "WAIT FOR PROCESS : proc : appear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : a :: : b : appear : 5000 : 0",
                "WAIT FOR PROCESS : a :: : b : appear : 5000 : 0",
            ),
            (
                "WAIT FOR : Notepad : appear : 5000 : 0",
                "WAIT FOR : Notepad : appear : 5000 : 0",
            ),
            (
                "WAIT FOR WINDOW : Notepad : disappear",
                "WAIT FOR : Notepad : disappear : 0 : 0",
            ),
            (
                "WAIT FOR WINDOW : a : disappear : appear",
                "WAIT FOR : a : disappear : 0 : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
    }

    #[test]
    fn caption_describe_copy_with_separator_in_name_loads() {
        // IF WINDOW EXISTS / IF WINDOW IN FOCUS / IF PROCESS
        // EXISTS / CLOSE WINDOW / SWITCH TO WINDOW show only
        // the caption/name in the command list; the regex flag
        // is not a displayed column. When the caption itself
        // contains `" : "`, copying those columns into a `.mcr`
        // split into extra fields and the positional flag read
        // a caption segment as the flag: non-`0`/`1` segments
        // loaded as regex-off against a truncated caption, so
        // the command silently targeted the wrong window or
        // process (and a save baked the truncation in). A copy
        // with no flag-like field after the caption now
        // re-joins the whole tail as the caption, with the
        // unshown flag at its regex-off default, like the
        // WAIT FOR PROCESS/WINDOW describe copies. Canonical
        // readings keep their meaning: a real `0`/`1` flag
        // (including extra trailing fields after it and the
        // anchored overlapping-separator form), a colon-merged
        // flag, and — at the canonical three-field length,
        // where it is indistinguishable from a caption
        // segment — a flag-attempt spelling (`true`, `01`)
        // that a hand-authored line may carry in the flag
        // slot. A caption segment that itself looks like the
        // flag likewise resolves positionally.
        let cases = [
            // Separator-bearing captions/names, 1-3 separators,
            // across all five commands sharing the shape.
            (
                "IF WINDOW EXISTS : Settings : General",
                "IF WINDOW EXISTS : Settings :: General : 0",
            ),
            (
                "IF WINDOW IN FOCUS : Settings : General",
                "IF WINDOW IN FOCUS : Settings :: General : 0",
            ),
            (
                "IF PROCESS EXISTS : my : proc",
                "IF PROCESS EXISTS : my :: proc : 0",
            ),
            (
                "CLOSE WINDOW : Settings : General",
                "CLOSE WINDOW : Settings :: General : 0",
            ),
            (
                "SWITCH TO WINDOW : a : b : c",
                "SWITCH TO WINDOW : a :: b :: c : 0",
            ),
            (
                "CLOSE WINDOW : a : b : c : d",
                "CLOSE WINDOW : a :: b :: c :: d : 0",
            ),
            // Overlapping separator inside the caption.
            ("CLOSE WINDOW : a : : b", "CLOSE WINDOW : a :: : b : 0"),
            // Canonical readings kept.
            ("CLOSE WINDOW : Notepad : 1", "CLOSE WINDOW : Notepad : 1"),
            (
                "CLOSE WINDOW : Notepad : 1 : extra",
                "CLOSE WINDOW : Notepad : 1",
            ),
            (
                "CLOSE WINDOW : Notepad : : 1",
                "CLOSE WINDOW : Notepad : : 1",
            ),
            (
                "IF WINDOW EXISTS : a :: : b : 1",
                "IF WINDOW EXISTS : a :: : b : 1",
            ),
            (
                "IF WINDOW EXISTS : Notepad : true",
                "IF WINDOW EXISTS : Notepad : 0",
            ),
            (
                "IF WINDOW EXISTS : Notepad : 01",
                "IF WINDOW EXISTS : Notepad : 0",
            ),
            // A flag-like caption segment resolves positionally,
            // as does a flag-like field later in the tail.
            ("CLOSE WINDOW : a : 1 : b", "CLOSE WINDOW : a : 1"),
            ("CLOSE WINDOW : a : b : 1", "CLOSE WINDOW : a :: b : 1"),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
    }

    #[test]
    fn open_file_describe_copy_with_separator_in_arguments_loads() {
        // OPEN FILE shows the filename and arguments in the
        // command list; the run-as-administrator flag is not a
        // displayed column. The dialog refuses `" : "` in the
        // filename (a raw middle field with no anchor before
        // it, like the COPY FILE source), but accepts it in
        // the arguments, whose canonical line anchors the flag
        // last. Copying the displayed columns of such a command
        // into a `.mcr` therefore splits the arguments into
        // extra fields with no flag at all, and the positional
        // flag read an arguments segment as the flag: the
        // arguments silently truncated at the first separator
        // (and a save baked the loss in). With no flag-like
        // field after the filename there is no canonical tail
        // to anchor, so the whole tail re-joins as the
        // arguments with the unshown flag at its off default,
        // like the caption describe copies. Canonical readings
        // keep their meaning: a real `0`/`1` flag (anchored
        // behind separator-bearing arguments, or positional
        // with extra trailing fields), a colon-merged flag,
        // and — at the canonical four-field length, where the
        // fixture corpus pins them in the flag slot — a
        // flag-attempt spelling (`yes`, `2`, `00`). An
        // arguments segment that itself looks like the flag
        // resolves positionally only when no real flag anchors
        // the end of the line; behind an anchored flag it is
        // arguments text, as the writer emits it.
        let cases = [
            // Separator-bearing arguments, 1-2 separators.
            (
                "OPEN FILE : tool.exe : --title a : b",
                "OPEN FILE : tool.exe : --title a : b : 0",
            ),
            (
                "OPEN FILE : tool.exe : a : b : c",
                "OPEN FILE : tool.exe : a : b : c : 0",
            ),
            // Arguments starting with the separator.
            (
                "OPEN FILE : tool.exe :  : b",
                "OPEN FILE : tool.exe :  : b : 0",
            ),
            // Past the canonical length a flag-attempt segment
            // is arguments text, not a flag with junk after it.
            (
                "OPEN FILE : tool.exe : a : yes : b",
                "OPEN FILE : tool.exe : a : yes : b : 0",
            ),
            // Plain displayed columns (no separator) already load.
            (
                "OPEN FILE : tool.exe : --flag",
                "OPEN FILE : tool.exe : --flag : 0",
            ),
            // Canonical readings kept.
            (
                "OPEN FILE : tool.exe : a : b : 1",
                "OPEN FILE : tool.exe : a : b : 1",
            ),
            (
                "OPEN FILE : tool.exe : args : 1 : extra",
                "OPEN FILE : tool.exe : args : 1",
            ),
            (
                "OPEN FILE : tool.exe : args : : 1",
                "OPEN FILE : tool.exe : args : : 1",
            ),
            (
                "OPEN FILE : tool.exe : args : yes",
                "OPEN FILE : tool.exe : args : 0",
            ),
            (
                "OPEN FILE : tool.exe : args : 2",
                "OPEN FILE : tool.exe : args : 0",
            ),
            (
                "OPEN FILE : tool.exe : args : 00",
                "OPEN FILE : tool.exe : args : 0",
            ),
            // A flag-like arguments segment resolves positionally
            // only when no flag anchors the end of the line: with
            // no trailing flag there is no canonical tail, so the
            // segment is indistinguishable from the flag itself
            // (plus ignored extra fields).
            (
                "OPEN FILE : tool.exe : a : 1",
                "OPEN FILE : tool.exe : a : 1",
            ),
            (
                "OPEN FILE : tool.exe : a : 1 : b",
                "OPEN FILE : tool.exe : a : 1",
            ),
            // But the writer emits separator-bearing arguments
            // raw ahead of the real flag, so a flag-like segment
            // inside them (`--count : 1 : --verbose`, or arguments
            // ending in ` : 1`) sits in the positional flag slot
            // of a canonical line whose flag anchors the last
            // field. That line must reload as written instead of
            // truncating the arguments at the segment and
            // flipping run-as-administrator to the segment.
            (
                "OPEN FILE : tool.exe : --count : 1 : --verbose : 0",
                "OPEN FILE : tool.exe : --count : 1 : --verbose : 0",
            ),
            (
                "OPEN FILE : tool.exe : a : 1 : 0",
                "OPEN FILE : tool.exe : a : 1 : 0",
            ),
            (
                "OPEN FILE : tool.exe : a : 0 : b : 1",
                "OPEN FILE : tool.exe : a : 0 : b : 1",
            ),
            (
                "OPEN FILE : tool.exe : a : 1 : : 1",
                "OPEN FILE : tool.exe : a : 1 : : 1",
            ),
            (
                "OPEN FILE : tool.exe :  : 1 : b : 0",
                "OPEN FILE : tool.exe :  : 1 : b : 0",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
    }

    #[test]
    fn enum_name_spellings_load_for_numeric_enum_fields() {
        // SHUTDOWN, MOVE WINDOW state and IF CLIPBOARD compare
        // type are the remaining numeric-enum `.mcr` fields: the
        // dialogs and command list name them (Shutdown/Reboot/
        // Log Off/Lock, Maximize/Minimize/Normal,
        // Equals/Contains/GreaterThan/Empty), but a hand-authored
        // line using the displayed name aborted the whole load
        // (SHUTDOWN, MOVE WINDOW) or silently fell back to Equals
        // (IF CLIPBOARD, flipping the branch). Like the mouse/
        // keyboard event names and WAIT mode, the name spellings
        // load and re-save in the canonical numeric form.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for (line, expected) in [
            ("SHUTDOWN : Shutdown", "SHUTDOWN : 1"),
            ("SHUTDOWN : ShutDown", "SHUTDOWN : 1"),
            ("SHUTDOWN : reboot", "SHUTDOWN : 2"),
            ("SHUTDOWN : Log Off", "SHUTDOWN : 3"),
            ("SHUTDOWN : LogOff", "SHUTDOWN : 3"),
            ("SHUTDOWN : LOCK", "SHUTDOWN : 4"),
            // Numeric forms unchanged, out-of-range included.
            ("SHUTDOWN : 2", "SHUTDOWN : 2"),
            ("SHUTDOWN : 9", "SHUTDOWN : 9"),
            // MOVE WINDOW file codes: 0 Normal, 1 Maximized,
            // 2 Minimized (the dialog radio labels).
            (
                "MOVE WINDOW : Notepad : 0 : Normal : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 0 : 0 : 10 : 20 : 800 : 600",
            ),
            (
                "MOVE WINDOW : Notepad : 0 : Maximize : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 0 : 1 : 10 : 20 : 800 : 600",
            ),
            (
                "MOVE WINDOW : Notepad : 1 : minimized : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 1 : 2 : 10 : 20 : 800 : 600",
            ),
            // Overlapping-separator caption anchoring still finds
            // the tail when the state is a word.
            (
                "MOVE WINDOW : a :: : b : 0 : Maximize : 10 : 20 : 800 : 600",
                "MOVE WINDOW : a :: : b : 0 : 1 : 10 : 20 : 800 : 600",
            ),
            // IF CLIPBOARD compare type names.
            (
                "IF CLIPBOARD EQUALS : hello : 0 : Equals",
                "IF CLIPBOARD EQUALS : hello : 0 : 0",
            ),
            (
                "IF CLIPBOARD EQUALS : hello : 0 : Contains",
                "IF CLIPBOARD EQUALS : hello : 0 : 1",
            ),
            (
                "IF CLIPBOARD EQUALS : 5 : 1 : Greater Than",
                "IF CLIPBOARD EQUALS : 5 : 1 : 2",
            ),
            (
                "IF CLIPBOARD EQUALS : hello : 0 : empty",
                "IF CLIPBOARD EQUALS : hello : 0 : 3",
            ),
            // Separator text before a word compare type anchors.
            (
                "IF CLIPBOARD EQUALS : a : b : 0 : Contains",
                "IF CLIPBOARD EQUALS : a :: b : 0 : 1",
            ),
        ] {
            assert_eq!(round_trip(line), expected, "`{line}`");
            assert_eq!(round_trip(expected), expected, "`{expected}`");
        }
        // Unknown names keep the old behaviour: a parse error for
        // SHUTDOWN/MOVE WINDOW, the Equals fallback for
        // IF CLIPBOARD.
        assert!(crate::mcr::parse_commands("SHUTDOWN : Hibernate").is_err());
        assert!(crate::mcr::parse_commands(
            "MOVE WINDOW : Notepad : 0 : Fullscreen : 10 : 20 : 800 : 600"
        )
        .is_err());
        assert_eq!(
            round_trip("IF CLIPBOARD EQUALS : hello : 0 : Bogus"),
            "IF CLIPBOARD EQUALS : hello : 0 : 0"
        );
    }

    #[test]
    fn bare_name_describe_copy_of_image_and_csharp_commands_loads() {
        // FIND IMAGE, IF IMAGE and RUN CSHARP show no detail
        // columns in the command list — `describe()` is the name
        // alone, unlike every sibling whose displayed columns
        // already load (FIND PIXEL's hex colour, WAIT FOR
        // PROCESS's name, MOVE WINDOW's caption + rect).
        // Copying that displayed name into a `.mcr` therefore
        // produced a bare keyword line, which aborted the whole
        // macro load on the missing payload field instead of
        // loading the command with the unshown payload at its
        // empty default — the same state the canonical
        // empty-payload lines (`FIND IMAGE :  : 0`,
        // `IF IMAGE : `, `RUN CSHARP : `) already load, and
        // which re-saves in canonical form. Only the bare name
        // is rescued: a present but malformed payload keeps its
        // parse error, and canonical lines are unchanged.
        let cases = [
            ("FIND IMAGE", "FIND IMAGE :  : 0 : 0 : "),
            ("find image", "FIND IMAGE :  : 0 : 0 : "),
            ("IF IMAGE", "IF IMAGE :  : 0 : 0 : 0 : "),
            ("RUN CSHARP", "RUN CSHARP : "),
            // Canonical empty-payload forms load identically.
            ("FIND IMAGE :  : 0", "FIND IMAGE :  : 0 : 0 : "),
            ("IF IMAGE : ", "IF IMAGE :  : 0 : 0 : 0 : "),
            ("RUN CSHARP : ", "RUN CSHARP : "),
            // Canonical lines with payloads are unchanged.
            ("RUN CSHARP : var x = 1 + 1;", "RUN CSHARP : var x = 1 + 1;"),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
            // The re-saved canonical line reloads as itself.
            let reloaded = crate::mcr::parse_commands(canonical)
                .unwrap_or_else(|e| panic!("reparse `{canonical}`: {e}"));
            assert_eq!(reloaded[0].lock().unwrap().to_line(), canonical);
        }
        // A bare name inside a macro no longer aborts the load
        // of the commands around it.
        let commands = crate::mcr::parse_commands("DELAY : 5\nFIND IMAGE\nDELAY : 6").unwrap();
        assert_eq!(commands.len(), 3);
        // A present but malformed payload still errors.
        assert!(crate::mcr::parse_commands("FIND IMAGE : Qk1G").is_err());
        assert!(crate::mcr::parse_commands("IF IMAGE : Qk1G").is_err());
    }

    #[test]
    fn bare_name_describe_copy_of_blank_detail_commands_loads() {
        // The single-text-detail commands show one detail column
        // that is legitimately blank — an empty COMMENT/MESSAGE
        // BOX/TYPE TEXT, a prompt-mode SET CLIPBOARD (its stored
        // text is masked blank), an Empty-compare IF CLIPBOARD, an
        // unnamed window/process wait. Copying that displayed row
        // into a `.mcr` produces the bare keyword, which aborted
        // the whole macro load on the missing text field, even
        // though the same state written with the separator
        // (`TYPE TEXT : `) loads and re-saves canonically — the
        // blank-detail sibling of the FIND IMAGE/IF IMAGE/RUN
        // CSHARP bare-name rescue above. Only the bare name is
        // rescued, at the empty-text defaults; commands whose
        // detail column is never blank (numeric, chord, mode,
        // rect) keep their truncated-line errors.
        let cases = [
            ("LABEL", "LABEL : "),
            ("comment", "COMMENT : "),
            ("GOTO", "GOTO : "),
            ("PLAY MACRO", "PLAY MACRO : "),
            ("TYPE TEXT", "TYPE TEXT : "),
            ("TYPE DATE", "TYPE DATE : "),
            ("TYPE ENVIRONMENT", "TYPE ENVIRONMENT : "),
            (
                "SET CLIPBOARD",
                "SET CLIPBOARD :  : 0 : Please enter the text to store in clipboard:",
            ),
            ("WAIT FOR PROCESS", "WAIT FOR PROCESS :  : appear : 0 : 0"),
            ("IF MESSAGE", "IF MESSAGE : "),
            ("IF FILE EXISTS", "IF FILE EXISTS : "),
            ("IF CLIPBOARD", "IF CLIPBOARD EQUALS :  : 0 : 0"),
            ("IF WINDOW EXISTS", "IF WINDOW EXISTS :  : 0"),
            ("IF WINDOW IN FOCUS", "IF WINDOW IN FOCUS :  : 0"),
            ("IF PROCESS EXISTS", "IF PROCESS EXISTS :  : 0"),
            ("MESSAGE BOX", "MESSAGE BOX : "),
            ("OPEN URL", "OPEN WEBSITE : "),
            ("DELETE FILE", "DELETE FILE : "),
            ("DIAL-UP/VPN", "RASCONNECT : "),
            ("CLOSE WINDOW", "CLOSE WINDOW :  : 0"),
            ("SWITCH TO WINDOW", "SWITCH TO WINDOW :  : 0"),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
            // The re-saved canonical line reloads as itself.
            let reloaded = crate::mcr::parse_commands(canonical)
                .unwrap_or_else(|e| panic!("reparse `{canonical}`: {e}"));
            assert_eq!(reloaded[0].lock().unwrap().to_line(), canonical);
        }
        // A bare name inside a macro no longer aborts the load
        // of the commands around it.
        let commands = crate::mcr::parse_commands("DELAY : 5\nCOMMENT\nDELAY : 6").unwrap();
        assert_eq!(commands.len(), 3);
        // Detail columns that are never blank keep their
        // truncated-line errors.
        for line in [
            "REPEAT",
            "SHUTDOWN",
            "INCREMENT CLIPBOARD",
            "IF ITERATION",
            "WAIT FOR WINDOW",
            "WAIT FOR USER",
            "MOUSE",
            "KEYBOARD",
            "MOVE WINDOW",
            "FIND PIXEL",
            // A separator with its payload missing is not the
            // bare displayed row.
            "GOTO :",
            "TYPE TEXT :",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "{line}");
        }
    }

    #[test]
    fn trailing_blank_displayed_columns_load() {
        // The command list always shows the name plus three
        // detail columns, padding a short `describe()` with
        // blank columns, so copying a whole displayed row into
        // a `.mcr` can carry trailing blank columns after the
        // shown detail. Most commands already tolerate those
        // blanks (MOUSE/KEYBOARD/WAIT FOR USER/FIND PIXEL), but
        // DELAY read the first blank as its randomize flag and
        // aborted on the missing/blank randomize amount, MOVE
        // WINDOW read the blank past its displayed rect as a
        // rect field, IF PIXEL COLOR only recognised its
        // hex-only displayed form with no blank columns after
        // it, and the name-only FIND IMAGE / IF IMAGE rows
        // aborted on the blank similarity column. The padded
        // displayed forms load as the same commands and re-save
        // canonically, with the unshown fields at their
        // defaults.
        let cases = [
            ("DELAY : 500 : ", "DELAY : 500"),
            ("DELAY : 500 :  : ", "DELAY : 500"),
            (
                "MOVE WINDOW : Notepad : 10 : 20 : 800 : 600 : ",
                "MOVE WINDOW : Notepad : 0 : 0 : 10 : 20 : 800 : 600",
            ),
            (
                "MOVE WINDOW : Settings : General : 10 : 20 : 800 : 600 : ",
                "MOVE WINDOW : Settings :: General : 0 : 0 : 10 : 20 : 800 : 600",
            ),
            (
                "IF PIXEL COLOR : FF0000 : ",
                "IF PIXEL COLOR EQUALS : 0 : 0 : 16711680 : 0",
            ),
            (
                "IF PIXEL COLOR : FF0000 :  : ",
                "IF PIXEL COLOR EQUALS : 0 : 0 : 16711680 : 0",
            ),
            ("FIND IMAGE :  :  : ", "FIND IMAGE :  : 0 : 0 : "),
            ("IF IMAGE :  :  : ", "IF IMAGE :  : 0 : 0 : 0 : "),
            // Canonical lines keep their exact reading.
            ("DELAY : 500 : 1 : 100", "DELAY : 500 : 1 : 100"),
            (
                "MOVE WINDOW : Notepad : 1 : 1 : 10 : 20 : 800 : 600",
                "MOVE WINDOW : Notepad : 1 : 1 : 10 : 20 : 800 : 600",
            ),
            (
                "IF PIXEL COLOR EQUALS : 10 : 20 : 16711680 : 1",
                "IF PIXEL COLOR EQUALS : 10 : 20 : 16711680 : 1",
            ),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
            let reloaded = crate::mcr::parse_commands(canonical)
                .unwrap_or_else(|e| panic!("reparse `{canonical}`: {e}"));
            assert_eq!(reloaded[0].lock().unwrap().to_line(), canonical);
        }
        // Malformed neighbours keep their parse errors: a
        // present randomize flag with its amount missing or
        // blank, a garbage flag, a rect short a field or
        // carrying a non-integer behind the blank column, a
        // garbage column after the displayed colour, and a
        // malformed image payload behind blank columns.
        for line in [
            "DELAY : 500 : 1",
            "DELAY : 500 : 1 : ",
            "DELAY : 500 : garbage : ",
            "MOVE WINDOW : Notepad : 10 : 20 : 800 : ",
            "MOVE WINDOW : Notepad : 10 : 20 : wide : 600 : ",
            "IF PIXEL COLOR : FF0000 : garbage",
            "IF PIXEL COLOR : FF0000 :  : garbage",
            "FIND IMAGE : Qk1G :  : ",
            "IF IMAGE : Qk1G :  : ",
        ] {
            assert!(crate::mcr::parse_commands(line).is_err(), "{line}");
        }
    }

    #[test]
    fn trailing_blank_displayed_columns_of_text_commands_load() {
        // The text-detail sibling of
        // `trailing_blank_displayed_columns_load`: a copied
        // displayed row for a command showing one text column
        // carries two blank detail columns after the text
        // (`TYPE TEXT : hello :  : `), and a command showing
        // two text columns carries one (`OPEN FILE : app.exe
        // : --flag : `). Where the canonical line escapes the
        // text or carries a non-blank tail after it, those
        // blanks are not payload: absorbing them silently
        // changed the typed/clipboard/message text (or the
        // caption/name/arguments targeted) on load and baked
        // the change in on re-save. The padded displayed
        // forms load as the shown command, unshown fields at
        // their defaults, and re-save canonically — including
        // shown text that itself contains the separator or
        // ends in a space, which the exact blank-column count
        // leaves intact.
        let cases = [
            ("TYPE TEXT : hello :  : ", "TYPE TEXT : hello"),
            ("TYPE TEXT : a : b :  : ", "TYPE TEXT : a :: b"),
            ("TYPE TEXT : hello  :  : ", "TYPE TEXT : hello "),
            ("TYPE TEXT : hello :  :  : ", "TYPE TEXT : hello :: "),
            ("MESSAGE BOX : hello :  : ", "MESSAGE BOX : hello"),
            ("IF MESSAGE : hello :  : ", "IF MESSAGE : hello"),
            (
                "SET CLIPBOARD : hello :  : ",
                "SET CLIPBOARD : hello : 0 : Please enter the text to store in clipboard:",
            ),
            (
                "SET CLIPBOARD : a : b :  : ",
                "SET CLIPBOARD : a :: b : 0 : Please enter the text to store in clipboard:",
            ),
            (
                "IF CLIPBOARD : hello :  : ",
                "IF CLIPBOARD EQUALS : hello : 0 : 0",
            ),
            ("CLOSE WINDOW : Notepad :  : ", "CLOSE WINDOW : Notepad : 0"),
            (
                "CLOSE WINDOW : Settings : General :  : ",
                "CLOSE WINDOW : Settings :: General : 0",
            ),
            (
                "IF WINDOW EXISTS : Notepad :  : ",
                "IF WINDOW EXISTS : Notepad : 0",
            ),
            (
                "WAIT FOR PROCESS : notepad :  : ",
                "WAIT FOR PROCESS : notepad : appear : 0 : 0",
            ),
            (
                "WAIT FOR PROCESS : my : proc :  : ",
                "WAIT FOR PROCESS : my :: proc : appear : 0 : 0",
            ),
            (
                "WAIT FOR WINDOW : Settings : General : disappear : ",
                "WAIT FOR : Settings :: General : disappear : 0 : 0",
            ),
            (
                "OPEN FILE : app.exe : --flag : ",
                "OPEN FILE : app.exe : --flag : 0",
            ),
            (
                "OPEN FILE : app.exe : a : b : ",
                "OPEN FILE : app.exe : a : b : 0",
            ),
            ("RUN CSHARP :  :  : ", "RUN CSHARP : "),
            // Canonical lines keep their exact reading: escaped
            // separator text, trailing-space text, a blank
            // prompt, a prompt itself ending in blank columns
            // behind its flag, a regex flag, a disappear wait
            // with a blank tail, and raw last-field text (whose
            // writer emits the value verbatim, so a trailing
            // blank-column shape there is the value itself and
            // is indistinguishable from a copied row).
            ("TYPE TEXT : a :: b", "TYPE TEXT : a :: b"),
            ("TYPE TEXT : hello ", "TYPE TEXT : hello "),
            ("TYPE TEXT : hello :: ", "TYPE TEXT : hello :: "),
            (
                "SET CLIPBOARD : hello : 0 : ",
                "SET CLIPBOARD : hello : 0 : ",
            ),
            (
                "SET CLIPBOARD : hello : 0 : note :  : ",
                "SET CLIPBOARD : hello : 0 : note :  : ",
            ),
            (
                "IF CLIPBOARD EQUALS : hello : 1 : 1",
                "IF CLIPBOARD EQUALS : hello : 1 : 1",
            ),
            ("CLOSE WINDOW : Notepad : 1", "CLOSE WINDOW : Notepad : 1"),
            (
                "WAIT FOR PROCESS : notepad : disappear :  : ",
                "WAIT FOR PROCESS : notepad : disappear : 0 : 0",
            ),
            (
                "OPEN FILE : app.exe : --flag : 1 : ",
                "OPEN FILE : app.exe : --flag : 1",
            ),
            (
                "OPEN WEBSITE : https://example.com :  : ",
                "OPEN WEBSITE : https://example.com :  : ",
            ),
            ("COMMENT : hello :  : ", "COMMENT : hello :  : "),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
            let reloaded = crate::mcr::parse_commands(canonical)
                .unwrap_or_else(|e| panic!("reparse `{canonical}`: {e}"));
            assert_eq!(reloaded[0].lock().unwrap().to_line(), canonical, "{line}");
        }
    }

    #[test]
    fn padded_bare_command_rows_load() {
        // The bare-command sibling of
        // `trailing_blank_displayed_columns_load`: a no-argument
        // command shows only its name, so copying its displayed
        // row (name plus three blank detail columns) into a
        // `.mcr` pads it to `ENDIF :  :  : `. That row matched
        // neither the bare switch (the separators are not
        // padding) nor any field keyword, so it was silently
        // dropped on load — for ELSE/ENDIF/ENDREPEAT that broke
        // the surrounding IF/REPEAT structure, and a re-save
        // baked the loss in. Two or more blank columns load as
        // the bare command and re-save canonically.
        let cases = [
            ("BREAKPOINT :  :  : ", "BREAKPOINT"),
            ("ENDIF :  :  : ", "ENDIF"),
            ("END IF :  :  : ", "ENDIF"),
            ("ELSE :  :  : ", "ELSE"),
            ("ENDREPEAT :  :  : ", "ENDREPEAT"),
            ("END REPEAT :  :  : ", "ENDREPEAT"),
            ("EXIT LOOP :  :  : ", "EXIT LOOP"),
            ("PAUSE PLAYBACK :  :  : ", "PAUSE PLAYBACK"),
            ("PASTE :  :  : ", "PASTE"),
            ("CLEAR CLIPBOARD :  :  : ", "CLEAR CLIPBOARD"),
            ("WAIT FOR CURSOR :  :  : ", "WAIT FOR CURSOR"),
            // Two blank columns, and the case/padding tolerance
            // the bare keyword itself already has.
            ("ENDIF :  : ", "ENDIF"),
            (" endif :  :  : ", "ENDIF"),
        ];
        for (line, canonical) in cases {
            let commands =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(commands.len(), 1, "{line}");
            assert_eq!(commands[0].lock().unwrap().to_line(), canonical, "{line}");
        }
        // A padded ELSE/ENDIF inside a macro keeps the IF
        // structure instead of dropping both rows.
        let commands =
            crate::mcr::parse_commands("IF MESSAGE : x\nELSE :  :  : \nENDIF :  :  : ").unwrap();
        assert_eq!(commands.len(), 3);
        // The pinned single-separator quirk is unchanged
        // (`ENDIF :` / `ENDIF : ` is not an ENDIF), a non-blank
        // column is not padding, and unknown names still skip.
        for line in [
            "ENDIF :",
            "ENDIF : ",
            "PASTE : ",
            "ENDIF :  : x",
            "ELSE : x : ",
            "BOGUS :  :  : ",
        ] {
            assert!(
                crate::mcr::parse_commands(line).unwrap().is_empty(),
                "{line}"
            );
        }
    }
}
