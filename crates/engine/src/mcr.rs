//! Port of `MacroCommand.ReadCommandsFromFile` /
//! `ReadCommandsFromMultilineString` / `CreateFromCommandString`
//!.
//!
//! # Architecture
//!
//! This module owns EVERY line-level quirk of the `.mcr` text format; the
//! concrete command types implement [`CommandParser`] to declare what they
//! match and how to build themselves:
//!
//! * [`parse_commands`] / [`parse_commands_with`] — file port
//!   (`ReadCommandsFromFile`): skips `Trim() == ""` lines **without trimming
//!   the line itself**, handles the `<int> : ` delay prefix, then delegates
//!   to [`parse_line`].
//! * [`parse_multiline`] / [`parse_multiline_with`] — multiline-string port
//!   (`ReadCommandsFromMultilineString`): `Split('\n')`, skip
//!   `IsNullOrWhiteSpace`, segment into [`parse_command_string`] — **no
//!   delay-prefix handling** and **no `\r` trim**: the reference behaviour
//!   passes the raw segment (trailing `\r` included) to
//!   `CreateFromCommandString`.
//! * [`parse_line`] — one raw line including the optional `<int> : ` delay
//!   prefix; may produce 0, 1 or 2 commands (a synthesized `DELAY` plus the
//!   real command).
//! * [`parse_command_string`] — the `CreateFromCommandString` port for a
//!   single already-delay-stripped line.
//!
//! # Line-level quirks preserved verbatim
//!
//! * Lines are **not trimmed** before parsing; only blank/whitespace-only
//!   lines are skipped. Payload fields keep their padding verbatim;
//!   only the command keyword itself tolerates padding (below).
//! * Delay prefix: the FIRST `" : "` splits an integer prefix. `int.TryParse`
//!   semantics (surrounding whitespace and sign allowed, overflow rejected —
//!   `99999999999999999999 : DELAY` stays a whole unknown line). The prefix is
//!   consumed whenever it parses, even for `0`/negative; a `DelayCommand` is
//!   only prepended when the value is `> 0`. A remainder of exactly `DELAY`
//!   consumes the whole line. The delay is emitted **before** the command is
//!   parsed, so `100 : NOT A REAL COMMAND` still yields `DelayCommand(100)`.
//! * Bare keywords are matched against the whole line BEFORE the trailing
//!   `" :"` strip and field split (so `ENDIF :` parses to null, not ENDIF).
//!   A bare name padded with two or more blank columns (`ENDIF :  :  : `,
//!   a copied displayed row) still loads as the bare command instead of
//!   being silently dropped; a non-blank column matches nothing.
//!   `LABEL`/`COMMENT` are `StartsWith` + `Substring(8)`/`Substring(10)`
//!   prefix matches checked in the same pre-split phase — no separator is
//!   required and a too-short line is a parse **error**, not null.
//! * Trailing `" :"` (space-colon) is stripped **once**, then the line is
//!   split on the literal `" : "` keeping empty fields.
//! * Command names match up to ASCII case and padding (`mouse`,
//!   `MOUSE`, ` goto : top`, `ENDIF ` with a trailing space,
//!   `exit  loop`): a hand-authored variant used to match nothing
//!   and the whole command was silently dropped on load. The
//!   factory always sees the canonical spelling; unknown names
//!   still parse to null.
//! * Field separators likewise tolerate hand-authored spellings
//!   (`GOTO:top`, tab/NBSP padding around the colon, a bare-colon
//!   `Mouse:1:2:Click`, `100:GOTO:top`): the canonical `" : "`
//!   split always runs first and its payloads are never
//!   reinterpreted — the flexible re-split only rescues a line
//!   the canonical split dropped or could not build, payload
//!   colons (`12:30`, `https://…`) stay verbatim, and unknown
//!   lines still parse to null. Saving always writes `" : "`.
//!
//! # What factories must do themselves
//!
//! * Field-level unescaping — `mcr` hands factories the raw split fields:
//!   - [`crate::unescape_text`] (`{#crlf#}` -> CRLF, then ` :: ` -> ` : `)
//!     for text payloads: `MESSAGE BOX`, `TYPE TEXT`, `IF MESSAGE`,
//!     `IF CLIPBOARD EQUALS`, `SET CLIPBOARD` (write side escapes
//!     symmetrically via `escape_text`).
//!   - [`unescape_title`] (` :: ` -> ` : ` only) for window/process titles:
//!     `WAIT FOR`, `CLOSE WINDOW`, `SWITCH TO WINDOW`, `IF WINDOW EXISTS`,
//!     `IF PROCESS EXISTS`, `WAIT FOR PROCESS`, `IF WINDOW IN FOCUS`,
//!     `MOVE WINDOW` caption.
//!   - [`unescape_csharp`] (`{#crlf#}` only) for `RUN CSHARP` — ` :: ` must
//!     survive literally.
//!   - No unescape at all for the raw fields: `LABEL`, `COMMENT`, `GOTO`,
//!     `PLAY MACRO`/`DELETE FILE`/`IF FILE EXISTS`/`COPY FILE`/`OPEN FILE`
//!     paths and arguments, `TYPE DATE`, `TYPE ENVIRONMENT`, `OPEN
//!     WEBSITE`, `RASCONNECT`, `REPEAT`/`SET CLIPBOARD` prompt text. Their
//!     `" :: "` is literal (raw-field fixtures), and `{#crlf#}` is
//!     literal too except in `RUN CSHARP`. The raw fields that are a
//!     command's last field and re-join the split tail on load
//!     (`GOTO`, `PLAY MACRO`, `IF FILE EXISTS`, `TYPE DATE`, `TYPE
//!     ENVIRONMENT`, `SET CLIPBOARD` prompt text, `RUN CSHARP` code)
//!     carry an interior `" : "` verbatim, and every raw last field
//!     (those plus `DELETE FILE`, `COPY FILE` destination, `OPEN
//!     WEBSITE`, `RASCONNECT`) writes a trailing `" :"` / lone `":"`
//!     with a sacrificial `" :"` suffix (`raw_last_field`) for the
//!     trailing strip to consume, so those tail shapes reload
//!     exactly too. `LABEL`/`COMMENT` are prefix fields — never
//!     stripped or split — so every spelling is already exact. The
//!     remaining raw shapes cannot be represented: an interior
//!     `" : "` in a non-re-joined last field (`DELETE FILE`, `COPY
//!     FILE` destination, `OPEN WEBSITE`, `RASCONNECT`) or in a
//!     middle field (`OPEN FILE` filename/arguments, `COPY FILE`
//!     source), and a trailing `" :"` in a middle field (those plus
//!     the `REPEAT` prompt, whose loader anchors the last two fields
//!     and re-joins the prompt, so its interior `" : "` and lone
//!     `":"` do round-trip). Escaping those fields would change the
//!     meaning of existing files (a file named `a :: b.txt` would
//!     load as `a : b.txt`), and joining trailing fields on parse
//!     would break the extra-fields-ignored behaviour of hand-edited
//!     files — so the format keeps the loss there and the edit
//!     dialogs reject those spellings instead. Paste and
//!     ImportMacro feed text through this same parser, so they
//!     cannot smuggle an unrepresentable raw value into the
//!     collection either — truncation/shift happens at parse time,
//!     and serialize -> re-parse is stable from there.
//! * All `int`/`uint` parsing and array indexing — return `Err(message)` for
//!   malformed fields, mirroring `int.Parse`/`array[n]` throws.
//! * Coordinate prefixes `R`/`C`, rect field orders, base64 image payloads,
//!   etc. — see the fixture corpus manifest (`tests/fixtures/mcr/MANIFEST.md`).

use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use crate::command::{parse_integer, MacroCommand, SharedCommand};
use crate::primitives::{
    culture_ends_with, culture_index_of, culture_starts_with, utf16_unit_to_byte,
    utf16_units_prefix_len,
};

/// Parse error carrying the 1-based source line number and the raw
/// (untrimmed) line text, mirroring where the specified `CreateFromCommandString`
/// throw surfaces inside `ReadCommandsFromFile`.
#[derive(Debug, Clone)]
pub struct ParseError {
    /// 1-based line number in the parsed text.
    pub line: usize,
    /// Raw source line, exactly as read (untrimmed).
    pub line_text: String,
    /// What failed, e.g. a factory's `int.Parse`-style message.
    pub message: String,
}

impl ParseError {
    fn new(ctx: &LineCtx<'_>, message: impl Into<String>) -> Self {
        Self {
            line: ctx.number,
            line_text: ctx.raw.to_string(),
            message: message.into(),
        }
    }
}

/// Cap on how much of a parse-error message / source line is echoed
/// back to the user. Both can embed an arbitrarily long corrupt line
/// (a 1 MB `DELAY : 999…` line produced a 2 MB stderr dump — message
/// and line each echoing the whole field); the raw values stay
/// available in [`ParseError::message`] / [`ParseError::line_text`]
/// for programmatic consumers, only the human-facing rendering is
/// truncated, with the true length noted. The head backs off
/// to a grapheme boundary, so a cluster straddling the cap
/// drops whole instead of leaving half of itself against the
/// ellipsis.
pub fn truncate_error_text(s: &str) -> String {
    const MAX_CHARS: usize = 160;
    let total = s.chars().count();
    if total <= MAX_CHARS {
        return s.to_string();
    }
    let head = crate::display_text::grapheme_safe_prefix(s, MAX_CHARS);
    format!("{head}… ({total} chars total)")
}

/// Largest macro file [`read_text_csharp`] will load. A `.mcr` is
/// text (embedded images are base64 lines), so even a macro carrying
/// many screenshots stays far below this; past it the whole-file read
/// plus decode copies are an OOM-abort risk rather than a macro.
pub const MAX_MACRO_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Most commands one parse will produce. Bounds the allocation a
/// many-line file (or pasted text) can force — each command is a
/// heap-allocated shared slot — while staying far above any recorded
/// or hand-written macro. PLAY MACRO inlining has its own, tighter
/// budget in the collection.
pub const MAX_PARSED_COMMANDS: usize = 1_000_000;

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (line {}, `{}`)",
            truncate_error_text(&self.message),
            self.line,
            truncate_error_text(&self.line_text)
        )
    }
}

impl Error for ParseError {}

/// Source position attached to every parse for error reporting.
struct LineCtx<'a> {
    number: usize,
    raw: &'a str,
}

/// What `mcr` matched on a line, handed to the owning [`CommandParser`].
#[derive(Debug)]
pub enum MatchedLine<'a> {
    /// The whole line spells `keyword` (C# bare `switch (vData)`
    /// cases like `ENDIF`, `PAUSE PLAYBACK`, `WAIT FOR CURSOR`), up
    /// to ASCII case and padding; `keyword` is the canonical form.
    Bare { keyword: &'a str },
    /// The line starts with `keyword` and `payload` is the result of the specified
    /// `Substring(offset)` char-count slice (`LABEL` -> 8, `COMMENT` -> 10).
    /// Not separator-split and not unescaped.
    Prefixed { keyword: &'a str, payload: String },
    /// The line was split on `" : "` after the trailing `" :"` strip;
    /// `fields[0]` is the canonical `keyword` (the authored spelling
    /// may differ in case/padding) and the payload fields are
    /// verbatim, including empty ones (`StringSplitOptions.None`).
    Fields {
        keyword: &'a str,
        fields: Vec<&'a str>,
    },
}

/// A successfully parsed line's output. The `*_detailed` variants return these
/// so the collection can spot `PLAY MACRO` for inlining; the plain
/// `Vec<SharedCommand>` variants drop the marker.
pub struct ParsedCommand {
    pub command: SharedCommand,
    /// `PLAY MACRO : file` target filename, for collection-level inlining
    /// (`PlayList.Add`'s `item is PlayMacroCommand` check that rewrites the
    /// sub-macro's labels with `#extN` suffixes). `None` for every other
    /// command — only the `PLAY MACRO` factory overrides
    /// [`CommandParser::play_macro_filename`].
    pub play_macro_file: Option<String>,
}

/// One `.mcr` command type's parser. `mcr` owns every line-level quirk and
/// only asks a factory to (a) declare what it matches and (b) build the
/// command from a [`MatchedLine`]. One instance per command type or family is
/// typical; instances are shared behind the registry, so keep them stateless.
pub trait CommandParser: Send + Sync {
    /// Whole-line keywords matched before the trailing `" :"`
    /// strip and field split (`switch (vData)`: `BREAKPOINT`, `ENDIF`,
    /// `ELSE`, `ENDREPEAT`, `EXIT LOOP`, `CLEAR CLIPBOARD`, `PAUSE PLAYBACK`,
    /// `PASTE`, `WAIT FOR CURSOR`), up to ASCII case and padding
    /// (see `keyword_matches`); `build` sees the canonical spelling.
    fn bare_keywords(&self) -> &'static [&'static str] {
        &[]
    }

    /// Prefix-style commands as `(prefix, payload_offset)` pairs: a line
    /// starting with `prefix` yields `MatchedLine::Prefixed` whose payload is
    /// the specified `Substring(offset)` char slice (`LABEL` -> 8, `COMMENT` -> 10).
    /// Checked after bare keywords and before the trailing-`" :"` strip; a
    /// line shorter than `offset` chars is a parse error (the specified
    /// `Substring` throw), never null.
    fn line_prefixes(&self) -> &'static [(&'static str, usize)] {
        &[]
    }

    /// Keywords matched against `fields[0]` after the trailing `" :"` strip
    /// and `" : "` split — the big `switch (array[0])`, up to ASCII
    /// case and padding (see `keyword_matches`); `build` sees the
    /// canonical spelling in `keyword` and `fields[0]`.
    fn field_keywords(&self) -> &'static [&'static str] {
        &[]
    }

    /// Build the command for a match. Return `Err(message)` for malformed
    /// fields — this mirrors the specified `int.Parse`/`array[n]` throws that make
    /// `CreateFromCommandString` throw (and abort the whole file parse).
    /// `mcr` attaches the line number and raw line text.
    fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String>;

    /// `PLAY MACRO` only: return the referenced filename (`fields[1]`) so the
    /// collection can inline the sub-macro with `#extN` label suffixes
    /// (`PlayList.Add`). Default `None` — every other command ignores this.
    fn play_macro_filename(&self, fields: &[&str]) -> Option<String> {
        let _ = fields;
        None
    }
}

/// Box a concrete command into a [`SharedCommand`] slot.
pub fn shared_command(cmd: impl MacroCommand + 'static) -> SharedCommand {
    Arc::new(Mutex::new(cmd))
}

/// Window/process title unescape — the symmetric `Replace(" :: ", " : ")`
/// only. `{#crlf#}` is NOT special here (unlike [`crate::unescape_text`]).
/// Used by `WAIT FOR`, `CLOSE WINDOW`, `SWITCH TO WINDOW`, `IF WINDOW EXISTS`,
/// `IF PROCESS EXISTS`, `WAIT FOR PROCESS`, `IF WINDOW IN FOCUS`, `MOVE WINDOW`.
pub fn unescape_title(s: &str) -> String {
    s.replace(" :: ", " : ")
}

/// `RUN CSHARP` unescape — `{#crlf#}` -> CRLF **only**; ` :: ` must survive
/// literally inside code and comments.
pub fn unescape_csharp(s: &str) -> String {
    s.replace("{#crlf#}", "\r\n")
}

// ---------------------------------------------------------------------------
// Parser registry — `parse_commands`/`parse_multiline` resolve factories here;
// `commands` modules (or lib.rs assembly) call `register_command_parser`.
// ---------------------------------------------------------------------------

static PARSERS: OnceLock<Mutex<Vec<Box<dyn CommandParser>>>> = OnceLock::new();

fn parsers() -> &'static Mutex<Vec<Box<dyn CommandParser>>> {
    PARSERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register a command parser. Called once per command type/family at startup
/// (e.g. from `lib.rs` assembling the `commands` modules). Do NOT call while
/// a parse is in flight — the registry lock is held for the whole parse.
pub fn register_command_parser(parser: Box<dyn CommandParser>) {
    parsers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(parser);
}

// ---------------------------------------------------------------------------
// Line-level parsing
// ---------------------------------------------------------------------------

/// The `<int> : ` delay prefix: returns `(byte_end_of_prefix, value)`.
/// Mirrors `IndexOf(" : ")` + `int.TryParse(Substring(0, num))` —
/// surrounding whitespace and a sign are allowed, overflow and
/// non-numeric fail.
///
/// `IndexOf` is culture-sensitive (CurrentCulture): collation-ignorable
/// chars inside the separator span are skipped (`"5 :\u{AD} DELAY"`
/// still finds the prefix), and the returned index is the first
/// NON-IGNORABLE matched UTF-16 unit. `Substring(num + 3)` is then a
/// blind +3-unit slice — NOT the end of the ignorable-extended match —
/// reproduced via [`utf16_unit_to_byte`].
fn delay_prefix(text: &str) -> Option<(usize, i32)> {
    let num = culture_index_of(text, " : ")?;
    // `Substring(0, num)` — `num` is always a char boundary (it is the
    // UTF-16 offset of a significant char).
    let byte_start = utf16_unit_to_byte(text, num);
    let ms = parse_integer(&text[..byte_start])? as i32;
    let end = utf16_unit_to_byte(text, num + " : ".len());
    Some((end, ms))
}

/// The hand-authored delay-prefix spellings (`100:GOTO : top`,
/// `100\t:\tGOTO:top`): an integer, then `ws* : ws*`. Only a
/// candidate — [`parse_raw_line`] keeps it only when the remainder
/// actually parses as a command, so a stray `12:30` line does not
/// gain a delay the canonical form would not have given it.
/// Returns `(byte_end_of_prefix, value)` like [`delay_prefix`].
fn flexible_delay_prefix(text: &str) -> Option<(usize, i32)> {
    // Leading padding is space/tab only: an NBSP before the
    // integer is not `.NET` integer padding, and that pinned
    // grammar (`\u{A0}100 : DELAY` is not a delay) must not be
    // rescued by the separator tolerance.
    let s = text.trim_start_matches([' ', '\t']);
    let mut i = usize::from(s.starts_with(['+', '-']));
    let digits_start = i;
    while s[i..].starts_with(|c: char| c.is_ascii_digit()) {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    let ms = parse_integer(&s[..i])? as i32;
    let after = s[i..].trim_start_matches(is_separator_whitespace);
    let rest = after.strip_prefix(':')?;
    let rest = rest.trim_start_matches(is_separator_whitespace);
    // A canonical `" : "` separator that reached here already
    // failed the canonical grammar (overflow, NBSP padding, …);
    // only genuinely non-canonical separators are rescued.
    if &s[i..s.len() - rest.len()] == " : " {
        return None;
    }
    Some((text.len() - rest.len(), ms))
}

/// `Substring(start)` counting UTF-16 code units, like the specified
/// `Substring(8)`/`Substring(10)` used for `LABEL`/`COMMENT` — non-BMP
/// chars count as 2 units. Returns `None` when the line has fewer than
/// `start` UTF-16 units — the specified out-of-range throw. A boundary that
/// splits a surrogate pair yields a lone surrogate in C#; Rust `String`
/// can't hold one, so `from_utf16_lossy` emits U+FFFD instead.
pub(crate) fn substring_utf16(s: &str, start: usize) -> Option<String> {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() < start {
        return None;
    }
    Some(String::from_utf16_lossy(&units[start..]))
}

/// Build a `DelayCommand` for the `<int> : ` prefix path by dispatching a
/// synthesized `DELAY : <ms>` field line to the registered `DELAY` factory —
/// the same route the `DELAY : 500` line itself takes.
fn build_delay(
    ms: i32,
    factories: &[Box<dyn CommandParser>],
    ctx: &LineCtx<'_>,
) -> Result<SharedCommand, ParseError> {
    let ms_text = ms.to_string();
    let fields = vec!["DELAY", ms_text.as_str()];
    for f in factories {
        if f.field_keywords().contains(&"DELAY") {
            return f
                .build(MatchedLine::Fields {
                    keyword: "DELAY",
                    fields,
                })
                .map_err(|m| ParseError::new(ctx, m));
        }
    }
    Err(ParseError::new(
        ctx,
        "delay prefix present but no parser is registered for `DELAY`",
    ))
}

fn build_matched(
    f: &dyn CommandParser,
    matched: MatchedLine<'_>,
    ctx: &LineCtx<'_>,
) -> Result<ParsedCommand, ParseError> {
    f.build(matched)
        .map(|command| ParsedCommand {
            command,
            play_macro_file: None,
        })
        .map_err(|m| ParseError::new(ctx, m))
}

/// Whether `candidate` spells the canonical command `keyword` up to
/// the hand-authored-line tolerance the mode fields already apply
/// (mouse/keyboard event names, WAIT appear/disappear): ASCII case
/// is ignored, padding around the keyword is trimmed, and a run of
/// whitespace between keyword words counts as the single space
/// (`goto`, `GOTO ` from `GOTO  : top`, ` exit  loop`). Without
/// it the whole command matched nothing and was silently dropped
/// on load — a trailing space after `ENDIF` broke the IF structure
/// and a lowercase `goto` never jumped, then a save baked the loss
/// in. Streamed without allocating: a mismatch stops at the first
/// differing char, so mega-line payloads cost nothing here.
fn keyword_matches(candidate: &str, keyword: &str) -> bool {
    let mut chars = candidate.chars().peekable();
    while chars.peek().is_some_and(|c| c.is_whitespace()) {
        chars.next();
    }
    for expected in keyword.chars() {
        if expected == ' ' {
            if !chars.peek().is_some_and(|c| c.is_whitespace()) {
                return false;
            }
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
        } else {
            match chars.next() {
                Some(c) if c.eq_ignore_ascii_case(&expected) => {}
                _ => return false,
            }
        }
    }
    chars.all(|c| c.is_whitespace())
}

/// Whitespace that may pad a hand-authored field separator: space,
/// tab, NBSP and the other Unicode spaces, but never a line break
/// (a `\r`/`\n` inside a payload is payload, not padding).
fn is_separator_whitespace(c: char) -> bool {
    c.is_whitespace() && c != '\n' && c != '\r'
}

/// Byte end of `keyword` spelled at the start of `text` up to ASCII
/// case and whitespace runs between its words (the prefix form of
/// [`keyword_matches`]), or `None` when the line does not start
/// with that keyword.
fn keyword_prefix_end(text: &str, keyword: &str) -> Option<usize> {
    let mut pos = 0;
    for expected in keyword.chars() {
        if expected == ' ' {
            let start = pos;
            while let Some(c) = text[pos..].chars().next() {
                if !is_separator_whitespace(c) {
                    break;
                }
                pos += c.len_utf8();
            }
            if pos == start {
                return None;
            }
        } else {
            let c = text[pos..].chars().next()?;
            if !c.eq_ignore_ascii_case(&expected) {
                return None;
            }
            pos += c.len_utf8();
        }
    }
    Some(pos)
}

/// Split the part of a hand-authored line after `keyword <sep>` into
/// fields. With `bare_colons` off, a separator is a colon padded by
/// separator whitespace on at least one side (`\t:\t`, ` :`, `: `) —
/// a bare colon inside the payload (`12:30`, `https://…`, a label
/// `a:b`) stays verbatim, and the escaped ` :: ` spelling is never
/// a separator. With `bare_colons` on, every colon separates; that
/// form is only tried after the padded form fails to build, so a
/// payload colon is only ever split when the line could not load
/// any other way (`Mouse:1:2:Click`).
fn split_flexible_rest(rest: &str, bare_colons: bool) -> Vec<&str> {
    if bare_colons {
        return rest.split(':').collect();
    }
    let mut fields = Vec::new();
    let mut field_start = 0;
    let mut i = 0;
    while i < rest.len() {
        let c = rest[i..].chars().next().unwrap();
        if is_separator_whitespace(c) {
            // Whitespace run, then a colon that is not half of the
            // escaped ` :: ` spelling: `ws+ : ws*` separates.
            let mut j = i;
            while j < rest.len() {
                let w = rest[j..].chars().next().unwrap();
                if !is_separator_whitespace(w) {
                    break;
                }
                j += w.len_utf8();
            }
            if rest[j..].starts_with(':') && !rest[j + 1..].starts_with(':') {
                let mut k = j + 1;
                while k < rest.len() {
                    let w = rest[k..].chars().next().unwrap();
                    if !is_separator_whitespace(w) {
                        break;
                    }
                    k += w.len_utf8();
                }
                fields.push(&rest[field_start..i]);
                field_start = k;
                i = k;
                continue;
            }
            i = j;
            continue;
        }
        if c == ':' && !rest[..i].ends_with(':') {
            // `: ws+` separates, unless the whitespace leads into
            // another colon (the escaped/empty-field spelling).
            let mut k = i + 1;
            while k < rest.len() {
                let w = rest[k..].chars().next().unwrap();
                if !is_separator_whitespace(w) {
                    break;
                }
                k += w.len_utf8();
            }
            if k > i + 1 && !rest[k..].starts_with(':') {
                fields.push(&rest[field_start..i]);
                field_start = k;
                i = k;
                continue;
            }
        }
        i += c.len_utf8();
    }
    fields.push(&rest[field_start..]);
    fields
}

/// A hand-authored field line whose separators are not the
/// canonical `" : "`: the keyword (ASCII case/padding tolerant,
/// longest match wins so `WAIT FOR PROCESS` beats `WAIT FOR`),
/// then `ws* : ws*` — including the bare `GOTO:top` form — then
/// the remaining fields per [`split_flexible_rest`]. A trailing
/// `ws+ :` is the sacrificial separator the canonical trailing
/// strip consumes, so it is dropped here too. Returns the factory
/// index, canonical keyword and fields (`fields[0]` canonical), or
/// `None` when no known keyword starts the line — unknown lines
/// still skip. Only consulted when the canonical split matched
/// nothing or failed to build, so canonical payloads are never
/// reinterpreted.
fn flexible_fields<'a>(
    text: &'a str,
    factories: &[Box<dyn CommandParser>],
    bare_colons: bool,
) -> Option<(usize, &'static str, Vec<&'a str>)> {
    let lead = text.trim_start();
    // (factory, keyword, rest, whitespace before the colon)
    let mut best: Option<(usize, &'static str, &'a str, bool)> = None;
    for (factory, f) in factories.iter().enumerate() {
        for &keyword in f.field_keywords() {
            let Some(end) = keyword_prefix_end(lead, keyword) else {
                continue;
            };
            let after = lead[end..].trim_start_matches(is_separator_whitespace);
            let Some(rest) = after.strip_prefix(':') else {
                continue;
            };
            // `DELAY :: 5` is the escaped-separator spelling, not a
            // separator: it stays unknown instead of aborting.
            if rest.starts_with(':') {
                continue;
            }
            let rest = rest.trim_start_matches(is_separator_whitespace);
            if best.is_none_or(|(_, k, _, _)| keyword.len() > k.len()) {
                best = Some((factory, keyword, rest, after.len() != lead[end..].len()));
            }
        }
    }
    let (factory, keyword, mut rest, ws_before_colon) = best?;
    // `GOTO :` is the canonical sacrificial form with its payload
    // field missing — a parse error, not an empty label. Only the
    // bare `GOTO:` spelling carries an empty payload.
    if rest.is_empty() && ws_before_colon {
        return None;
    }
    let trimmed = rest.trim_end_matches(is_separator_whitespace);
    if let Some(before_colon) = trimmed.strip_suffix(':') {
        if before_colon.ends_with(is_separator_whitespace) {
            rest = before_colon.trim_end_matches(is_separator_whitespace);
        }
    }
    let mut fields = vec![keyword];
    fields.extend(split_flexible_rest(rest, bare_colons));
    Some((factory, keyword, fields))
}

/// Build one field line through its factory, reading the
/// `PLAY MACRO` inlining marker from the same fields first.
fn build_fields(
    factories: &[Box<dyn CommandParser>],
    factory: usize,
    keyword: &'static str,
    fields: Vec<&str>,
    ctx: &LineCtx<'_>,
) -> Result<ParsedCommand, ParseError> {
    let f = &factories[factory];
    let play_macro_file = f.play_macro_filename(&fields);
    let parsed = build_matched(&**f, MatchedLine::Fields { keyword, fields }, ctx)?;
    Ok(ParsedCommand {
        play_macro_file,
        ..parsed
    })
}

/// Rescue a line the canonical `" : "` split could not load (no
/// keyword matched, or the build failed — e.g. a tab separator
/// between later fields) by re-splitting it with the hand-authored
/// separator spellings, padded form first and bare-colon form
/// second. `already_tried` is the field list that just failed: an
/// identical re-split is not retried, and the bare-colon form —
/// which splits payload colons too — only runs when the padded
/// form produced a genuinely different split and still failed
/// (`padded_failed` when the caller already tried it), never to
/// reinterpret a canonical line that errored for another reason.
/// A canonical line's rescue must also reveal MORE fields than
/// the canonical split found (`Mouse : 1\t: 2 : Click`): a
/// same-count re-split only reinterprets payload (a spaces-only
/// base64 field becoming empty), so its error stands. `None`
/// when no spelling builds, so the caller keeps its original
/// outcome (skip, or the original parse error).
fn rescue_flexible(
    text: &str,
    factories: &[Box<dyn CommandParser>],
    ctx: &LineCtx<'_>,
    already_tried: &[&str],
    padded_failed: bool,
) -> Option<ParsedCommand> {
    let mut bare_ok = padded_failed;
    for bare_colons in [false, true] {
        if bare_colons && !bare_ok {
            break;
        }
        if let Some((factory, keyword, fields)) = flexible_fields(text, factories, bare_colons) {
            if fields != already_tried
                && (padded_failed || fields.len() > already_tried.len())
            {
                if let Ok(parsed) = build_fields(factories, factory, keyword, fields, ctx) {
                    return Some(parsed);
                }
                bare_ok = true;
            }
        }
    }
    None
}

/// Port of `CreateFromCommandString`: bare keywords -> `LABEL`/`COMMENT`
/// prefixes -> trailing-`" :"` strip -> `" : "` split -> `fields[0]` dispatch.
/// Returns `Ok(None)` for unknown commands (the specified `default: return null`).
/// NOTE the deliberate divergence: `ReadCommandsFromFile` inserts that
/// null into the command list and `BulkAddCommands` then NRE-crashes on
/// `item.FormatListItem` — 0.1.0 cannot open a file with unknown lines at
/// all. This implementation skips them (never-crash policy), so newer-version `.mcr`
/// files still open partially.
fn command_from_string(
    text: &str,
    factories: &[Box<dyn CommandParser>],
    ctx: &LineCtx<'_>,
) -> Result<Option<ParsedCommand>, ParseError> {
    // `switch (vData)` before any stripping, with
    // [`keyword_matches`]' case/padding tolerance; the factory
    // sees the canonical keyword. `ENDIF :` still matches nothing
    // (the colon is not padding), as before.
    let bare_candidate = text.trim();
    for f in factories {
        if let Some(&keyword) = f
            .bare_keywords()
            .iter()
            .find(|&&keyword| keyword_matches(bare_candidate, keyword))
        {
            return build_matched(&**f, MatchedLine::Bare { keyword }, ctx).map(Some);
        }
    }
    // `StartsWith("LABEL")` / `StartsWith("COMMENT")` + `Substring` —
    // culture-sensitive (CurrentCulture): collation-ignorable chars are
    // skipped, so `LA\u{AD}BEL` matches `LABEL`. The payload offset is
    // still the absolute UTF-16 `Substring(8)`/`Substring(10)`.
    // Leading padding and ASCII case get the same tolerance as the
    // other keywords (` label : top`): the offset then counts from
    // the first non-padding char, so the payload is unchanged.
    let lead_trimmed = text.trim_start();
    for f in factories {
        for &(prefix, offset) in f.line_prefixes() {
            if culture_starts_with(lead_trimmed, prefix)
                || lead_trimmed
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            {
                let payload = substring_utf16(lead_trimmed, offset).ok_or_else(|| {
                    ParseError::new(
                        ctx,
                        format!(
                            "Substring({offset}) out of range for line starting with `{prefix}`"
                        ),
                    )
                })?;
                return build_matched(
                    &**f,
                    MatchedLine::Prefixed {
                        keyword: prefix,
                        payload,
                    },
                    ctx,
                )
                .map(Some);
            }
        }
    }
    // Trailing `" :"` stripped once — `EndsWith(" :")` is culture-sensitive
    // (CurrentCulture), so `"X : Y :\u{AD}"` still strips; the strip is the
    // blind `Substring(0, Length - 2)` UTF-16 slice, removing the LAST TWO
    // UNITS regardless of where the match sat. Then split on the literal
    // `" : "` keeping empty fields.
    let stripped = if culture_ends_with(text, " :") {
        let total_units: usize = text.chars().map(char::len_utf16).sum();
        &text[..utf16_units_prefix_len(text, total_units.saturating_sub(2))]
    } else {
        text
    };
    let mut fields: Vec<&str> = stripped.split(" : ").collect();
    // `switch (array[0])` with [`keyword_matches`]' tolerance; the
    // factory (and the PLAY MACRO marker check, which compares
    // `fields[0]` verbatim) sees the canonical keyword in both
    // places, payload fields verbatim.
    let keyword_candidate = fields[0].trim();
    for (factory, f) in factories.iter().enumerate() {
        if let Some(&keyword) = f
            .field_keywords()
            .iter()
            .find(|&&keyword| keyword_matches(keyword_candidate, keyword))
        {
            fields[0] = keyword;
            let tried = fields.clone();
            return match build_fields(factories, factory, keyword, fields, ctx) {
                Ok(parsed) => Ok(Some(parsed)),
                // A hand-authored separator between later fields
                // (`Mouse : 1\t:\t2 : Click`) leaves the canonical
                // fields unbuildable and used to abort the whole
                // file; rescue it if a flexible re-split builds,
                // otherwise keep the original error.
                Err(e) => match rescue_flexible(text, factories, ctx, &tried, false) {
                    Some(parsed) => Ok(Some(parsed)),
                    None => Err(e),
                },
            };
        }
    }
    // A padded bare-command row (`ENDIF :  :  : ` — the name
    // plus the blank detail columns a copied displayed row
    // carries) matched no field keyword and was silently
    // dropped, breaking the surrounding IF/REPEAT structure.
    // Two or more blank columns load as the bare command; the
    // single-separator quirk above (`ENDIF :`, `ENDIF : `)
    // and any non-blank column still match nothing. Keywords
    // that are also field/prefix commands never reach here:
    // their canonical reading already returned above.
    if fields.len() >= 3 && fields[1..].iter().all(|f| f.trim().is_empty()) {
        for f in factories {
            if let Some(&keyword) = f
                .bare_keywords()
                .iter()
                .find(|&&keyword| keyword_matches(keyword_candidate, keyword))
            {
                return build_matched(&**f, MatchedLine::Bare { keyword }, ctx).map(Some);
            }
        }
    }
    // No canonical keyword matched: a hand-authored separator
    // spelling (`GOTO:top`, `GOTO\t:\ttop`, NBSP padding) used to
    // drop the whole command silently. Rescue it when a known
    // keyword starts the line; unknown lines still skip, and a
    // known keyword with malformed fields still errors (the
    // padded-form build error, as the canonical path would).
    if let Some((factory, keyword, fields)) = flexible_fields(text, factories, false) {
        let tried = fields.clone();
        return match build_fields(factories, factory, keyword, fields, ctx) {
            Ok(parsed) => Ok(Some(parsed)),
            Err(e) => match rescue_flexible(text, factories, ctx, &tried, true) {
                Some(parsed) => Ok(Some(parsed)),
                None => Err(e),
            },
        };
    }
    Ok(None)
}

/// One raw line through the full `ReadCommandsFromFile` per-line pipeline:
/// blank check -> `<int> : ` delay prefix -> `CreateFromCommandString`.
/// Returns every command the line produces (delay first, then the command).
fn parse_raw_line(
    text: &str,
    factories: &[Box<dyn CommandParser>],
    ctx: &LineCtx<'_>,
) -> Result<Vec<ParsedCommand>, ParseError> {
    // `string.IsNullOrEmpty(text) || text.Trim() == ""` — the line itself is
    // NOT trimmed before parsing.
    if text.is_empty() || text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut rest = text;
    if let Some((end, ms)) = delay_prefix(text) {
        // Delay is emitted BEFORE the command parses — even when the command
        // turns out unknown (`100 : NOT A REAL COMMAND` -> delay only).
        if ms > 0 {
            out.push(ParsedCommand {
                command: build_delay(ms, factories, ctx)?,
                play_macro_file: None,
            });
        }
        rest = &text[end..];
        // `if (text == "DELAY") continue;` — checked before the
        // trailing-`" :"` strip inside command_from_string, with
        // the same case/padding tolerance as the keyword dispatch
        // (`100 : delay` is consumed like `100 : DELAY`, not an
        // abort on the field-less DELAY parser).
        if keyword_matches(rest.trim(), "DELAY") {
            return Ok(out);
        }
    } else if let Some((end, ms)) = flexible_delay_prefix(text) {
        // Hand-authored delay prefix (`100:GOTO:top`): keep it
        // only when the remainder is a real command (or the
        // consumed `DELAY`); an unknown remainder falls through
        // to the whole-line parse below, which skips the line
        // without inventing a delay. A malformed known command
        // errors, as it does after a canonical prefix.
        let rest = &text[end..];
        if keyword_matches(rest.trim(), "DELAY") {
            if ms > 0 {
                out.push(ParsedCommand {
                    command: build_delay(ms, factories, ctx)?,
                    play_macro_file: None,
                });
            }
            return Ok(out);
        }
        if let Some(parsed) = command_from_string(rest, factories, ctx)? {
            if ms > 0 {
                out.push(ParsedCommand {
                    command: build_delay(ms, factories, ctx)?,
                    play_macro_file: None,
                });
            }
            out.push(parsed);
            return Ok(out);
        }
    }
    if let Some(parsed) = command_from_string(rest, factories, ctx)? {
        out.push(parsed);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Parse ONE raw `.mcr` line (the `ReadCommandsFromFile` per-line pipeline,
/// `<int> : ` delay prefix included). Returns the commands the line produces:
/// empty for blank/whitespace-only/unknown/consumed lines, one normally, two
/// when a positive delay prefix precedes a command. Errors mirror the specified
/// throws (`Err(ParseError)` with `line == 1`).
pub fn parse_line(
    line: &str,
    factories: &[Box<dyn CommandParser>],
) -> Result<Vec<ParsedCommand>, ParseError> {
    // Already-decoded text handed straight to the parser gets the
    // same line-boundary U+FEFF/NUL rescue as the byte-decode
    // path. This is one already-split line, so only its very
    // start/end are boundaries; padding after an embedded
    // `\r`/`\n` is payload.
    let line = strip_single_line_boundary_padding(line);
    parse_raw_line(
        &line,
        factories,
        &LineCtx {
            number: 1,
            raw: &line,
        },
    )
}

/// [`parse_command_string`] using the global [`register_command_parser`]
/// registry — the `MacroRunner`-style entry point for callers that parse
/// one command per already-split line.
pub fn parse_command_string_default(text: &str) -> Result<Option<ParsedCommand>, ParseError> {
    crate::command_parsers::register_all();
    let factories = parsers().lock().unwrap_or_else(|e| e.into_inner());
    parse_command_string(text, &factories)
}

/// Port of `CreateFromCommandString` for a single already-delay-stripped
/// line — bare keywords, `LABEL`/`COMMENT` prefixes, trailing-`" :"` strip,
/// `" : "` split, `fields[0]` dispatch. `Ok(None)` = `return null`.
/// Errors are reported with `line == 1`; use [`parse_line`] when the line
/// came from a file so real line numbers are attached.
pub fn parse_command_string(
    text: &str,
    factories: &[Box<dyn CommandParser>],
) -> Result<Option<ParsedCommand>, ParseError> {
    // Same line-boundary U+FEFF/NUL rescue as the byte-decode
    // path: this text is one already-split line, so leading/
    // trailing padding can never be payload. (The internal
    // delay-prefix remainder is NOT a line start and is not
    // stripped, and neither is padding after an embedded
    // `\r`/`\n` inside a payload.)
    let text = strip_single_line_boundary_padding(text);
    command_from_string(
        &text,
        factories,
        &LineCtx {
            number: 1,
            raw: &text,
        },
    )
}

/// [`parse_command_string`] against the global registry — for callers
/// that parse line-by-line the way the specified `Clipboard.GetText` paste loop
/// does (unknown -> skip, parse failure -> abort the whole paste).
pub fn parse_command_string_auto(text: &str) -> Result<Option<SharedCommand>, ParseError> {
    crate::command_parsers::register_all();
    let factories = parsers().lock().unwrap_or_else(|e| e.into_inner());
    // Line-boundary padding strip, as in [`parse_command_string`].
    let text = strip_single_line_boundary_padding(text);
    Ok(command_from_string(
        &text,
        &factories,
        &LineCtx {
            number: 1,
            raw: &text,
        },
    )?
    .map(|p| p.command))
}

// ---------------------------------------------------------------------------
// File decoding — `File.OpenText`/`StreamReader` semantics
// ---------------------------------------------------------------------------

/// Read a `.mcr` text file the way `File.OpenText` does: BOM sniffing
/// (UTF-32 LE/BE, UTF-16 LE/BE, UTF-8 — UTF-32 first because `FF FE 00 00`
/// prefixes the UTF-16LE BOM), then UTF-8. Invalid bytes never fail the
/// read; `Err` only on IO failure.
///
/// Two deliberate data-loss rescues diverge from `StreamReader` (which
/// would mangle or empty the file, and a later Save would bake the loss
/// over the user's only copy):
/// * UTF-16LE/BE **without** a BOM (some editors' "Unicode" save) is
///   sniffed from its NUL-byte pattern — `StreamReader` decodes it as
///   UTF-8 and every line is unknown, so the macro opens EMPTY. When
///   the payload is mostly characters above U+00FF (CJK, much
///   Vietnamese) the NUL pattern is too weak, so a structural check
///   (an ASCII command keyword line near the top — leading
///   comment/unknown lines the parser skips do not defeat either
///   sniff — with no NUL or replacement chars) rescues those too.
/// * UTF-32LE/BE without a BOM is sniffed the same way (three NUL
///   bytes per unit in macro text); without the rescue it also opens
///   EMPTY, and a later Save would bake that loss over the only copy.
/// * Repeated leading BOMs (an editor prepending its BOM to a file
///   that already had one) are all stripped — keeping the extra
///   U+FEFF would silently drop the first command (or shift a
///   `LABEL` payload) and a later Save would bake that loss in.
///   The same applies to a U+FEFF at the start of any later line
///   (concatenated files, an editor inserting its BOM mid-file):
///   line-start U+FEFFs are stripped, while a U+FEFF inside a line
///   (e.g. in a `TYPE TEXT` payload) is left alone — the format is
///   line-based, so a line-start U+FEFF can never be payload.
/// * NUL padding at a line boundary (a fixed-buffer writer or a
///   clipboard manager appending terminators): a NUL run at a line
///   start, at a line end, or at EOF is stripped — keeping it
///   silently drops that line's command (a bare keyword no longer
///   matches verbatim) or shifts a `LABEL` payload so its `GOTO`
///   misses, and a later Save would bake that loss in. A NUL
///   inside a line (e.g. in a `TYPE TEXT` payload) is left alone:
///   only the boundary positions can never be payload.
/// * A truncated UTF-16/UTF-32 tail (a lone trailing byte, or
///   1-3 trailing bytes) is dropped instead of decoded as U+FFFD:
///   those bytes carry no complete character, and a U+FFFD glued
///   to the last line would corrupt it (a numeric field then
///   aborts the whole load) or bake into a text payload on Save.
///   The no-BOM sniffs likewise judge the whole-unit prefix, so
///   a truncated no-BOM UTF-16/UTF-32 file still rescues instead
///   of opening EMPTY. The parse entry points apply the same
///   line-boundary U+FEFF/NUL strip to already-decoded text.
/// * A byte that is not valid UTF-8 (a macro hand-edited and saved as
///   Windows-1252/ANSI, e.g. `é` = `0xE9` in `TYPE TEXT`) decodes as
///   Windows-1252 instead of U+FFFD. Valid UTF-8 spans are kept verbatim,
///   so a mostly-UTF-8 file with one legacy byte loses nothing either
///   way. Files this app or the reference writes are UTF-8 and never
///   reach the fallback.
///
/// Known limit, deliberately not sniffed: a macro saved in a legacy
/// double-byte or Vietnamese codepage (Shift-JIS, GBK, Windows-1258)
/// without a BOM also lands in the Windows-1252 fallback, so its ASCII
/// command structure parses but non-ASCII text fields come out as
/// per-byte mojibake (pinned by
/// `legacy_double_byte_encodings_decode_as_cp1252_mojibake`). There is
/// no certain structural rescue: Shift-JIS byte pairs are also valid
/// GBK (and vice versa, via halfwidth katakana) decoding to different
/// characters, and Windows-1258 differs from Windows-1252 in only 18
/// byte values, most text being byte-identical in both — so a heuristic
/// would eventually mis-decode a genuine Windows-1252 macro. Doing this
/// properly needs full mapping tables plus a language-scoring detector
/// (a new dependency), not a byte-pattern sniff. Re-saving such a file
/// as UTF-8 from its original editor is the supported path.
pub fn read_text_csharp(path: &str) -> std::io::Result<String> {
    read_text_csharp_path(std::path::Path::new(path))
}

/// [`read_text_csharp`] taking a `Path` verbatim — a non-UTF-8
/// file name (legal on Unix, e.g. from argv) must reach the open
/// byte-for-byte instead of through a lossy `String`.
pub fn read_text_csharp_path(path: &std::path::Path) -> std::io::Result<String> {
    // A FIFO/device/socket path would block the open/read indefinitely
    // (no writer, a terminal waiting for input) and the GUI open path
    // has no cancel once the read starts — fail fast instead. Regular
    // files and symlinks to them are unaffected; a missing path falls
    // through to the read so its error stays the OS "not found". The
    // probe alone is not the guard: the path can be swapped between
    // it and the open, so the loader below opens non-blocking on
    // unix and judges the opened file itself.
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let kind = meta.file_type();
            if kind.is_fifo() || kind.is_char_device() || kind.is_block_device() || kind.is_socket()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("not a regular file: {}", path.display()),
                ));
            }
        }
    }
    read_text_csharp_capped(path, MAX_MACRO_FILE_BYTES)
}

/// [`read_text_csharp`] with an explicit byte cap (the seam its tests
/// use, so they need no huge file). The path can be swapped between
/// any path-metadata check and the open — a sync tool or stray
/// cleanup racing an open — so on unix the open itself is
/// non-blocking (a swapped-in FIFO/device cannot park it) and the
/// opened file is judged regular and within the cap before any byte
/// is read; on Windows the opened handle's `GetFileType` is judged
/// the same way, since `std` metadata there calls named pipes and
/// character devices regular files. The size is checked again
/// on the bytes actually read, so a file that grows after the check still fails with a clear
/// error instead of being loaded whole. A missing path fails at the
/// open, so its error stays the OS "not found".
fn read_text_csharp_capped(path: &std::path::Path, cap: u64) -> std::io::Result<String> {
    let too_large = |len: u64| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "macro file is too large: {} ({len} bytes, limit {cap} bytes)",
                path.display()
            ),
        )
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    // Windows: `std` metadata calls a named pipe and a character
    // device `is_file()` (only directories and symlinks are not),
    // so the `is_file` judge below would wave `\\.\pipe\...`,
    // `CON` or `COM1` through to a read that parks until the pipe
    // writer closes or terminal/serial input arrives — the GUI
    // hang the unix probe + non-blocking open closed. Judge the
    // opened handle's `GetFileType` instead, before any byte is
    // read; opening a pipe/device itself does not park (a busy
    // pipe fails the open), so the post-open judge is in time.
    #[cfg(windows)]
    if !opened_file_is_regular_disk(&file) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    if meta.len() > cap {
        return Err(too_large(meta.len()));
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(decode_stream_reader(&bytes))
}

/// Win32 `FILE_TYPE_*` classification for the macro loader: only
/// a disk file is a regular macro. `FILE_TYPE_PIPE` (3, a named
/// pipe) and `FILE_TYPE_CHAR` (2, `CON`/`COM1`/`NUL`/...) would
/// park or stream the read; `FILE_TYPE_UNKNOWN` (0) is also how
/// `GetFileType` reports failure, so it is not waved through.
/// The `FILE_TYPE_REMOTE` bit (0x8000) is masked off so a macro
/// on a network share still loads. Pure (raw `u32`, no Win32
/// types) so the table is testable on any platform.
#[cfg(any(windows, test))]
fn windows_file_type_is_regular_disk(file_type: u32) -> bool {
    const FILE_TYPE_DISK: u32 = 0x0001;
    const FILE_TYPE_REMOTE: u32 = 0x8000;
    file_type & !FILE_TYPE_REMOTE == FILE_TYPE_DISK
}

/// [`windows_file_type_is_regular_disk`] on an opened file's
/// handle.
#[cfg(windows)]
fn opened_file_is_regular_disk(file: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::GetFileType;
    // SAFETY: `file` owns a live handle for the call's duration;
    // `GetFileType` only queries it.
    let file_type = unsafe { GetFileType(HANDLE(file.as_raw_handle())) };
    windows_file_type_is_regular_disk(file_type.0)
}

/// `StreamReader` decode for in-memory bytes — same BOM sniff + rescues
/// as [`read_text_csharp`]. Used by the compiled-runner payload path,
/// where the specified behaviour `new StreamReader(stream)` never fails on
/// byte content either.
pub fn decode_csharp_bytes(bytes: &[u8]) -> String {
    decode_stream_reader(bytes)
}

fn decode_stream_reader(bytes: &[u8]) -> String {
    let text = if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        decode_utf32(&bytes[4..], true)
    } else if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        decode_utf32(&bytes[4..], false)
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        decode_utf16(&bytes[2..], true)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        decode_utf16(&bytes[2..], false)
    } else if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        decode_utf8_legacy(&bytes[3..])
    } else if let Some(little_endian) = sniff_utf32_no_bom(bytes) {
        decode_utf32(bytes, little_endian)
    } else if let Some(little_endian) = sniff_utf16_no_bom(bytes) {
        decode_utf16(bytes, little_endian)
    } else {
        decode_utf8_legacy(bytes)
    };
    // Repeated/line-start BOMs and NUL padding: each branch above
    // strips at most one leading BOM, so a double-BOM file still
    // starts with U+FEFF, a concatenated file can carry one at
    // the start of a later line, and a fixed-buffer writer can
    // pad a line boundary with NULs. Any of those makes the line
    // unknown (silently dropped, then baked in by Save) or
    // shifts a `LABEL`/`COMMENT` payload. A macro line can never
    // legitimately start with U+FEFF or NUL, nor end with NUL
    // padding, so strip those at line boundaries only; U+FEFF/NUL
    // inside a line is payload and untouched.
    strip_line_boundary_padding(&text).into_owned()
}

/// Strip line-boundary padding — every U+FEFF at the start of a
/// line (file start, or right after a `\r`/`\n` terminator) and
/// every NUL run at a line start, line end, or EOF — the
/// whole-text/file line definition ([`csharp_lines`]). U+FEFF/NUL
/// anywhere else — inside a `TYPE TEXT`/`COMMENT` payload, after
/// leading spaces, after a `<int> : ` delay prefix — is kept.
/// Borrows when there is no U+FEFF or NUL at all, so the common
/// parse path allocates nothing.
fn strip_line_boundary_padding(text: &str) -> std::borrow::Cow<'_, str> {
    strip_boundary_padding(text, b"\r\n")
}

/// [`strip_line_boundary_padding`] for the multiline entry points,
/// whose segments split on `\n` only: a U+FEFF/NUL after a lone
/// `\r` is mid-segment payload (the raw segment keeps its `\r`),
/// not a segment boundary, and is kept verbatim.
fn strip_segment_boundary_padding(text: &str) -> std::borrow::Cow<'_, str> {
    strip_boundary_padding(text, b"\n")
}

/// [`strip_line_boundary_padding`] for the single-line entry
/// points ([`parse_line`], [`parse_command_string`]): the text is
/// one already-split line, so only its very start/end are
/// boundaries; a U+FEFF/NUL after an embedded `\r`/`\n` is
/// payload and is kept verbatim.
fn strip_single_line_boundary_padding(text: &str) -> std::borrow::Cow<'_, str> {
    strip_boundary_padding(text, b"")
}

/// Strip every run of U+FEFFs at the text start and right after
/// any of `terminators`, and every NUL run at those starts, right
/// before a terminator, or at EOF. Byte-level: the terminators
/// and NUL are ASCII and U+FEFF is the only char encoded as
/// `EF BB BF`, none of which occur inside a multibyte UTF-8
/// sequence, so removing them keeps the rest valid UTF-8.
fn strip_boundary_padding<'a>(text: &'a str, terminators: &[u8]) -> std::borrow::Cow<'a, str> {
    const BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
    let bytes = text.as_bytes();
    if !bytes.contains(&0) && !text.contains('\u{FEFF}') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut at_line_start = true;
    let mut i = 0;
    while i < bytes.len() {
        if at_line_start && bytes[i..].starts_with(BOM) {
            i += BOM.len();
            continue;
        }
        if bytes[i] == 0 {
            let mut j = i;
            while j < bytes.len() && bytes[j] == 0 {
                j += 1;
            }
            // Boundary padding (line start, line end, EOF) goes;
            // an interior run is payload and stays verbatim.
            if at_line_start || j == bytes.len() || terminators.contains(&bytes[j]) {
                i = j;
                continue;
            }
            out.extend_from_slice(&bytes[i..j]);
            i = j;
            at_line_start = false;
            continue;
        }
        out.push(bytes[i]);
        at_line_start = terminators.contains(&bytes[i]);
        i += 1;
    }
    std::borrow::Cow::Owned(String::from_utf8(out).unwrap_or_default())
}

/// UTF-8 decode where each byte that cannot start/continue a valid
/// sequence is read as Windows-1252 (the ANSI codepage a Windows editor
/// writes) instead of U+FFFD. Resync is one byte at a time so a legacy
/// byte never swallows following valid UTF-8.
fn decode_utf8_legacy(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                // `valid` is a char boundary by `Utf8Error`'s contract.
                out.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or(""));
                out.push(cp1252_char(rest[valid]));
                rest = &rest[valid + 1..];
            }
        }
    }
}

/// Windows-1252 byte -> char (WHATWG table; the five undefined slots map
/// to their C1 controls so no byte is silently dropped).
fn cp1252_char(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => b as char,
    }
}

/// Sniff UTF-32 without a BOM from the NUL pattern of its byte quads:
/// macro keywords/punctuation are ASCII/Latin-1, so in LE text the top
/// three bytes of most units are `0x00` (BE: the bottom three).
/// Requires no U+0000 unit, at least 3/4 of
/// units matching one direction (the rest may be e.g. astral or
/// high-BMP characters in TYPE TEXT), a first char that could start
/// a text file (a hand-edited macro may open with a `#`/`;`/non-ASCII
/// comment line the parser then skips, like every other encoding),
/// and either a line break or all-printable text — the same
/// guards as the UTF-16 sniff, so a UTF-8 file would need 3/4 of its
/// quads to be three-quarters NUL to false-positive, and such a file
/// parses to ~nothing as UTF-8 anyway. Returns `Some(little_endian)`.
fn sniff_utf32_no_bom(bytes: &[u8]) -> Option<bool> {
    // A truncated final unit (1-3 trailing bytes) must not reject
    // the whole file — sniff the whole-unit prefix; `decode_utf32`
    // drops the partial unit.
    let bytes = &bytes[..bytes.len() & !3];
    if bytes.len() < 16 {
        return None;
    }
    let quads = bytes.len() / 4;
    let (mut le, mut be, mut nul) = (0usize, 0usize, 0usize);
    for q in bytes.as_chunks::<4>().0 {
        match q {
            [0, 0, 0, 0] => nul += 1,
            [_, 0, 0, 0] => le += 1,
            [0, 0, 0, _] => be += 1,
            _ => {}
        }
    }
    if nul > 0 {
        return None;
    }
    let little_endian = if le * 4 >= quads * 3 && le > be * 4 {
        true
    } else if be * 4 >= quads * 3 && be > le * 4 {
        false
    } else {
        // Payload mostly above U+00FF (CJK/Vietnamese text): most
        // units carry two non-zero bytes, so the NUL pattern is too
        // weak. Fall back to the structural macro-text check.
        return [true, false].into_iter().find(|&le| {
            first_unit_is_text_start(bytes, 4, le)
                && looks_like_macro_text(&decode_utf32(bytes, le))
        });
    };
    let text = decode_utf32(bytes, little_endian);
    let first = text.chars().next()?;
    if !first_char_is_text_start(first) {
        return None;
    }
    let has_break = text.contains(['\r', '\n']);
    let all_printable = text
        .chars()
        .all(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n'));
    if has_break || all_printable {
        Some(little_endian)
    } else {
        None
    }
}

/// Sniff UTF-16 without a BOM from the NUL pattern of its byte pairs:
/// macro keywords/punctuation are ASCII/Latin-1, so in LE text the high
/// byte of most pairs is `0x00` (BE: the low byte). Requires no
/// U+0000 unit, at least 3/4 of pairs matching one direction
/// (the rest may be e.g. Vietnamese units above U+00FF, whose bytes are
/// both non-zero), a first char that could start a text file (a
/// hand-edited macro may open with a `#`/`;`/non-ASCII comment line
/// the parser then skips, like every other encoding), and either a
/// line break or all-printable text. A UTF-8 file would need 3/4 of its
/// byte pairs to end in NUL to false-positive — such a file parses to
/// ~nothing as UTF-8 anyway. Returns `Some(little_endian)`.
fn sniff_utf16_no_bom(bytes: &[u8]) -> Option<bool> {
    // A truncated final unit (odd trailing byte) must not reject
    // the whole file — sniff the even prefix; `decode_utf16`
    // drops the lone byte.
    let bytes = &bytes[..bytes.len() & !1];
    if bytes.len() < 8 {
        return None;
    }
    let pairs = bytes.len() / 2;
    let (mut le, mut be, mut nul) = (0usize, 0usize, 0usize);
    for p in bytes.as_chunks::<2>().0 {
        match p {
            [0, 0] => nul += 1,
            [_, 0] => le += 1,
            [0, _] => be += 1,
            _ => {}
        }
    }
    if nul > 0 {
        return None;
    }
    let little_endian = if le * 4 >= pairs * 3 && le > be * 4 {
        true
    } else if be * 4 >= pairs * 3 && be > le * 4 {
        false
    } else {
        // Payload mostly above U+00FF (CJK/Vietnamese text): both
        // bytes of most pairs are non-zero, so the NUL pattern is
        // too weak. Fall back to the structural macro-text check.
        return [true, false].into_iter().find(|&le| {
            first_unit_is_text_start(bytes, 2, le)
                && looks_like_macro_text(&decode_utf16(bytes, le))
        });
    };
    let text = decode_utf16(bytes, little_endian);
    let first = text.chars().next()?;
    if !first_char_is_text_start(first) {
        return None;
    }
    let has_break = text.contains(['\r', '\n']);
    let all_printable = text
        .chars()
        .all(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n'));
    if has_break || all_printable {
        Some(little_endian)
    } else {
        None
    }
}

/// Whether `c` could be the first character of a text macro file:
/// anything printable (commands start alphanumeric, but a
/// hand-edited file may open with a `#`/`;`/non-ASCII comment line
/// the parser skips) plus tab/CR/LF. Control chars and U+FFFD (an
/// invalid unit) still reject, so binary data whose units happen
/// to match the NUL pattern is not reinterpreted as text.
fn first_char_is_text_start(c: char) -> bool {
    c != '\u{FFFD}' && (!c.is_control() || matches!(c, '\t' | '\r' | '\n'))
}

/// Structural rescue check for no-BOM UTF-16/32 whose payload is
/// mostly above U+00FF, where the NUL-pattern sniff is too weak:
/// the decoded text must look like a macro — one of the first few
/// non-blank lines (a hand-edited file may open with comment lines
/// the parser skips) starts with an ASCII keyword (or `<int>`
/// delay prefix) followed by `" : "`, or is a bare ASCII keyword
/// line — with no NUL, no replacement chars and no other control
/// chars. Reinterpreting a genuine UTF-8/Windows-1252 file this
/// way cannot pass: it has no NUL bytes, so its first unit pairs
/// two ASCII bytes into a CJK char and no line-break unit can
/// form. Only the matching endianness can produce the ASCII
/// keyword, so trying LE then BE is unambiguous.
/// Cheap pre-filter for the structural rescue: the first unit must
/// be a character a text file can start with, so a large
/// non-UTF-16/32 file is never fully decoded just to be rejected.
fn first_unit_is_text_start(bytes: &[u8], unit: usize, little_endian: bool) -> bool {
    let Some(head) = bytes.get(..unit) else {
        return false;
    };
    let value = head.iter().enumerate().fold(0u32, |acc, (i, &b)| {
        let shift = if little_endian {
            i * 8
        } else {
            (unit - 1 - i) * 8
        };
        acc | (b as u32) << shift
    });
    // A high surrogate opens an astral character (e.g. an emoji in
    // a leading comment line); `looks_like_macro_text` still
    // rejects the decode if the pair never completes (U+FFFD).
    (0xD800..=0xDBFF).contains(&value)
        || char::from_u32(value).is_some_and(first_char_is_text_start)
}

fn looks_like_macro_text(text: &str) -> bool {
    if text.contains(['\0', '\u{FFFD}'])
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
    {
        return false;
    }
    // Leading comment/unknown lines are skipped by the parser in
    // every encoding, so they must not defeat the rescue either;
    // a keyword line within the first few non-blank lines counts.
    csharp_lines_iter(text)
        .filter(|l| !l.trim().is_empty())
        .take(16)
        .any(|line| {
            if let Some((keyword, _)) = line.split_once(" : ") {
                // `TYPE TEXT`, `Mouse`, `100` (delay prefix), `LABEL`, …
                !keyword.is_empty()
                    && keyword
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == ' ')
                    && keyword.chars().any(|c| c.is_ascii_alphanumeric())
            } else {
                // Bare keyword line (`ENDIF`, `ENDREPEAT`, …) — only
                // counts with a following line, so a lone
                // reinterpreted fragment of some other file cannot
                // qualify on its own.
                text.contains(['\r', '\n'])
                    && line.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
            }
        })
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if little_endian {
                u16::from_le_bytes(*c)
            } else {
                u16::from_be_bytes(*c)
            }
        })
        .collect();
    let mut out = String::new();
    for ch in char::decode_utf16(units) {
        out.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    // A lone trailing byte is a truncated final unit: it carries
    // no complete character, so drop it rather than appending
    // U+FFFD, which would corrupt the last line (a numeric field
    // then aborts the whole load) or bake into a text payload.
    out
}

fn decode_utf32(bytes: &[u8], little_endian: bool) -> String {
    let mut out = String::new();
    for c in bytes.as_chunks::<4>().0 {
        let v = if little_endian {
            u32::from_le_bytes(*c)
        } else {
            u32::from_be_bytes(*c)
        };
        out.push(char::from_u32(v).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    // A 1-3 byte tail is a truncated final unit: it carries no
    // complete character, so drop it rather than appending
    // U+FFFD, which would corrupt the last line (a numeric field
    // then aborts the whole load) or bake into a text payload.
    // A complete but invalid unit (surrogate, above U+10FFFF)
    // still decodes as U+FFFD, like a lone UTF-16 surrogate.
    out
}

/// `StreamReader.ReadLine` line splitting: `\r\n`, lone `\r` and `\n`
/// are all terminators (Rust `str::lines` only handles `\n`/`\r\n`).
/// Empty segments between consecutive terminators are yielded so error
/// line numbers match the physical line count.
pub fn csharp_lines(text: &str) -> Vec<&str> {
    csharp_lines_iter(text).collect()
}

/// Lazy [`csharp_lines`]: the parse entry points iterate instead of
/// collecting, so a blank-line-heavy file (millions of empty or
/// whitespace-only lines under the byte cap, producing no commands
/// for the command cap to bound) does not materialize a `&str` per
/// physical line before the first command is even looked at.
fn csharp_lines_iter(text: &str) -> CSharpLines<'_> {
    CSharpLines {
        text,
        start: Some(0),
    }
}

struct CSharpLines<'a> {
    text: &'a str,
    /// Byte offset of the next segment, `None` once exhausted. A
    /// trailing terminator yields no final empty segment (matching
    /// `ReadLine` returning null at EOF), while consecutive
    /// terminators yield the empty segment between them.
    start: Option<usize>,
}

impl<'a> Iterator for CSharpLines<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let start = self.start?;
        let bytes = self.text.as_bytes();
        if start >= bytes.len() {
            self.start = None;
            return None;
        }
        let mut i = start;
        while i < bytes.len() {
            if bytes[i] == b'\r' || bytes[i] == b'\n' {
                let segment = &self.text[start..i];
                if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 1;
                }
                self.start = Some(i + 1);
                return Some(segment);
            }
            i += 1;
        }
        self.start = None;
        Some(&self.text[start..])
    }
}

/// `ReadCommandsFromFile` port over in-memory text: skips `Trim() == ""`
/// lines, applies the `<int> : ` delay prefix per line, and collects every
/// parsed command. The first malformed line aborts with [`ParseError`]
/// (the specified throw). Uses the global [`register_command_parser`] registry —
/// see [`parse_commands_with`] to pass factories explicitly.
pub fn parse_commands(text: &str) -> Result<Vec<SharedCommand>, ParseError> {
    crate::command_parsers::register_all();
    let factories = parsers().lock().unwrap_or_else(|e| e.into_inner());
    parse_commands_with(text, &factories)
}

/// [`parse_commands`] returning [`ParsedCommand`]s so callers keep the
/// `PLAY MACRO` inlining marker.
pub fn parse_commands_detailed(text: &str) -> Result<Vec<ParsedCommand>, ParseError> {
    crate::command_parsers::register_all();
    let factories = parsers().lock().unwrap_or_else(|e| e.into_inner());
    parse_commands_detailed_with(text, &factories)
}

/// [`parse_commands`] with an explicit factory table — the variant unit tests
/// and lib.rs assembly use before/without touching the global registry.
pub fn parse_commands_with(
    text: &str,
    factories: &[Box<dyn CommandParser>],
) -> Result<Vec<SharedCommand>, ParseError> {
    Ok(parse_commands_detailed_with(text, factories)?
        .into_iter()
        .map(|p| p.command)
        .collect())
}

/// [`parse_commands_with`] returning [`ParsedCommand`]s (keeps
/// `play_macro_file`).
pub fn parse_commands_detailed_with(
    text: &str,
    factories: &[Box<dyn CommandParser>],
) -> Result<Vec<ParsedCommand>, ParseError> {
    parse_commands_detailed_capped(text, factories, MAX_PARSED_COMMANDS)
}

/// [`parse_commands_detailed_with`] with an explicit command cap (the
/// seam its tests use). Past the cap the parse fails at the offending
/// line instead of allocating commands without bound.
fn parse_commands_detailed_capped(
    text: &str,
    factories: &[Box<dyn CommandParser>],
    cap: usize,
) -> Result<Vec<ParsedCommand>, ParseError> {
    // Already-decoded text gets the byte-decode path's
    // line-boundary U+FEFF/NUL strip (concatenated files,
    // clipboard/import text).
    let text = strip_line_boundary_padding(text);
    let mut out = Vec::new();
    for (i, line) in csharp_lines_iter(&text).enumerate() {
        let ctx = LineCtx {
            number: i + 1,
            raw: line,
        };
        // `ReadCommandsFromFile`: `Trim() == ""` skip, untrimmed parse.
        if line.trim().is_empty() {
            continue;
        }
        out.extend(parse_raw_line(line, factories, &ctx)?);
        if out.len() > cap {
            return Err(ParseError::new(
                &ctx,
                format!("macro has more than {cap} commands"),
            ));
        }
    }
    Ok(out)
}

/// Lenient variant for `MacroFileParser`/`FileMacroParser` wiring
/// (`Fn(&str) -> Vec<SharedCommand>`): parses like [`parse_commands`] but
/// returns the commands collected **before the first error** instead of
/// propagating it — matching this function's documented contract and the
/// collection's "never an error" shape. (The `ReadCommandsFromFile`
/// throws and loses the whole list; partial collection is strictly more
/// useful for PLAY MACRO children, launcher replay and edit-flow import —
/// a deliberate, documented divergence.) The failing line contributes
/// nothing, including its `<int> : ` delay prefix. Prefer
/// [`parse_commands`] where the `Result` can be surfaced.
pub fn parse_commands_lossy(text: &str) -> Vec<SharedCommand> {
    crate::command_parsers::register_all();
    let factories = parsers().lock().unwrap_or_else(|e| e.into_inner());
    let text = strip_line_boundary_padding(text);
    let mut out = Vec::new();
    for (i, line) in csharp_lines_iter(&text).enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let ctx = LineCtx {
            number: i + 1,
            raw: line,
        };
        match parse_raw_line(line, &factories, &ctx) {
            Ok(cmds) => out.extend(cmds.into_iter().map(|p| p.command)),
            Err(_) => break,
        }
        // Same bound as the strict parse, applied as truncation: a
        // PLAY MACRO child is parsed whole before the collection's
        // inlining budget ever sees it.
        if out.len() >= MAX_PARSED_COMMANDS {
            out.truncate(MAX_PARSED_COMMANDS);
            break;
        }
    }
    out
}

/// `ReadCommandsFromMultilineString` port: `Split('\n')` with
/// `RemoveEmptyEntries`, skip `IsNullOrWhiteSpace` segments, then
/// [`parse_command_string`] — **no `<int> : ` delay prefix** and **no
/// `\r` trim**: the reference behaviour passes the raw segment
/// (trailing `\r` included) to `CreateFromCommandString`, so payload
/// fields keep their `\r` while the keyword match treats it as the
/// padding it is (a CRLF-pasted `ENDIF\r` still closes the IF).
/// Uses the global [`register_command_parser`] registry.
pub fn parse_multiline(text: &str) -> Result<Vec<SharedCommand>, ParseError> {
    crate::command_parsers::register_all();
    let factories = parsers().lock().unwrap_or_else(|e| e.into_inner());
    Ok(parse_multiline_with(text, &factories)?
        .into_iter()
        .map(|p| p.command)
        .collect())
}

/// [`parse_multiline`] with an explicit factory table, returning
/// [`ParsedCommand`]s (keeps `play_macro_file`).
///
/// Segments are passed RAW (no `TrimEnd('\r')`) — the reference
/// `ReadCommandsFromMultilineString` does not trim; an earlier
/// approximation trimmed `\r` and has been reverted for 1:1 fidelity
/// with the reference behaviour.
pub fn parse_multiline_with(
    text: &str,
    factories: &[Box<dyn CommandParser>],
) -> Result<Vec<ParsedCommand>, ParseError> {
    parse_multiline_capped(text, factories, MAX_PARSED_COMMANDS)
}

/// [`parse_multiline_with`] with an explicit command cap (the seam
/// its tests use) — pasted/imported text gets the same bound as a
/// file parse.
fn parse_multiline_capped(
    text: &str,
    factories: &[Box<dyn CommandParser>],
    cap: usize,
) -> Result<Vec<ParsedCommand>, ParseError> {
    // Segment-boundary U+FEFF/NUL strip, as at every parse entry
    // point. Segments split on `\n` only, so padding after a
    // lone `\r` is mid-segment payload and is kept — the
    // raw-segment `\r` behaviour below is unchanged.
    let text = strip_segment_boundary_padding(text);
    let mut out = Vec::new();
    for (i, segment) in text.split('\n').enumerate() {
        // `ReadCommandsFromMultilineString`: `IsNullOrWhiteSpace`
        // segment check on the RAW segment, then
        // `CreateFromCommandString(text)` on the UNTRIMMED segment —
        // a trailing `\r` stays in `vData`.
        if segment.trim().is_empty() {
            continue;
        }
        let ctx = LineCtx {
            number: i + 1,
            raw: segment,
        };
        if let Some(parsed) = command_from_string(segment, factories, &ctx)? {
            out.push(parsed);
            if out.len() > cap {
                return Err(ParseError::new(
                    &ctx,
                    format!("macro has more than {cap} commands"),
                ));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tests — line-level outcomes only, via recording mock factories. No concrete
// command types are required.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Dummy command satisfying `MacroCommand` for mock builds.
    struct Dummy;
    impl MacroCommand for Dummy {
        fn process(&mut self, _ctx: &mut crate::CommandContext) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "DUMMY"
        }
        fn to_line(&self) -> String {
            "DUMMY".to_string()
        }
    }

    /// Records every match as a string and builds a `Dummy`, or fails when
    /// `fail` is set. Stands in for the parallel command implementations.
    struct Mock {
        bare: &'static [&'static str],
        prefixes: &'static [(&'static str, usize)],
        fields: &'static [&'static str],
        log: Arc<StdMutex<Vec<String>>>,
        fail: bool,
        play_file: bool,
    }

    impl Mock {
        fn new(
            bare: &'static [&'static str],
            prefixes: &'static [(&'static str, usize)],
            fields: &'static [&'static str],
            log: &Arc<StdMutex<Vec<String>>>,
        ) -> Self {
            Self {
                bare,
                prefixes,
                fields,
                log: log.clone(),
                fail: false,
                play_file: false,
            }
        }
    }

    impl CommandParser for Mock {
        fn bare_keywords(&self) -> &'static [&'static str] {
            self.bare
        }
        fn line_prefixes(&self) -> &'static [(&'static str, usize)] {
            self.prefixes
        }
        fn field_keywords(&self) -> &'static [&'static str] {
            self.fields
        }
        fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String> {
            let desc = match &matched {
                MatchedLine::Bare { keyword } => format!("bare:{keyword}"),
                MatchedLine::Prefixed { keyword, payload } => format!("prefix:{keyword}:{payload}"),
                MatchedLine::Fields { keyword, fields } => {
                    format!("fields:{keyword}:{}", fields.join("|"))
                }
            };
            self.log.lock().unwrap().push(desc);
            if self.fail {
                return Err("mock int.Parse failure".to_string());
            }
            Ok(shared_command(Dummy))
        }
        fn play_macro_filename(&self, fields: &[&str]) -> Option<String> {
            if self.play_file {
                fields.get(1).map(|s| s.to_string())
            } else {
                None
            }
        }
    }

    const BARE: &[&str] = &[
        "BREAKPOINT",
        "ENDIF",
        "ELSE",
        "ENDREPEAT",
        "EXIT LOOP",
        "CLEAR CLIPBOARD",
        "PAUSE PLAYBACK",
        "PASTE",
        "WAIT FOR CURSOR",
    ];
    const PREFIXES: &[(&str, usize)] = &[("LABEL", 8), ("COMMENT", 10)];

    /// A typical factory set: DELAY + a few field commands + bare set +
    /// LABEL/COMMENT prefixes. `PLAY MACRO` is added per-test.
    fn std_factories(log: &Arc<StdMutex<Vec<String>>>) -> Vec<Box<dyn CommandParser>> {
        vec![
            Box::new(Mock::new(&[], &[], &["DELAY"], log)),
            Box::new(Mock::new(
                &[],
                &[],
                &["Mouse", "Keyboard", "TYPE TEXT", "GOTO"],
                log,
            )),
            Box::new(Mock::new(BARE, &[], &[], log)),
            Box::new(Mock::new(&[], PREFIXES, &[], log)),
        ]
    }

    fn new_log() -> Arc<StdMutex<Vec<String>>> {
        Arc::new(StdMutex::new(Vec::new()))
    }

    fn dump(log: &Arc<StdMutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    /// `unwrap_err` without the `T: Debug` bound (`SharedCommand` has none).
    fn expect_err<T>(r: Result<T, ParseError>) -> ParseError {
        match r {
            Err(e) => e,
            Ok(_) => panic!("expected parse error"),
        }
    }

    // -- blank lines & delay prefix -----------------------------------------

    #[test]
    fn blank_and_whitespace_lines_are_skipped_untrimmed_parse() {
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with("\n   \n\t\nENDIF\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(dump(&log), vec!["bare:ENDIF"]);
    }

    #[test]
    fn delay_prefix_emits_delay_before_command() {
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with(
            "100 : Mouse : 1 : 2 : Click\n250 : Keyboard : A : KeyPress\n",
            &f,
        )
        .unwrap();
        assert_eq!(cmds.len(), 4);
        assert_eq!(
            dump(&log),
            vec![
                "fields:DELAY:DELAY|100",
                "fields:Mouse:Mouse|1|2|Click",
                "fields:DELAY:DELAY|250",
                "fields:Keyboard:Keyboard|A|KeyPress",
            ]
        );
    }

    #[test]
    fn delay_prefix_consumed_but_no_delay_when_nonpositive() {
        let log = new_log();
        let f = std_factories(&log);
        // `0 : TYPE TEXT : ...` and `-5 : DELAY`: prefix consumed, no delay.
        let cmds = parse_commands_with("0 : TYPE TEXT : hi\n-5 : DELAY\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(dump(&log), vec!["fields:TYPE TEXT:TYPE TEXT|hi"]);
    }

    #[test]
    fn delay_prefix_delay_remainder_consumes_line() {
        let log = new_log();
        let f = std_factories(&log);
        // `500 : DELAY` -> single DelayCommand(500); `0 : DELAY` -> nothing.
        let cmds = parse_commands_with("500 : DELAY\n0 : DELAY\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(dump(&log), vec!["fields:DELAY:DELAY|500"]);
    }

    #[test]
    fn delay_prefix_emitted_even_when_command_unknown() {
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with("100 : NOT A REAL COMMAND\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(dump(&log), vec!["fields:DELAY:DELAY|100"]);
    }

    #[test]
    fn delay_prefix_overflow_is_not_a_prefix() {
        let log = new_log();
        let f = std_factories(&log);
        // i32-overflowing int -> TryParse fails -> whole line is one unknown.
        let cmds = parse_commands_with("99999999999999999999 : DELAY\n", &f).unwrap();
        assert!(cmds.is_empty());
        assert!(dump(&log).is_empty());
    }

    #[test]
    fn delay_prefix_allows_sign() {
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with("+7 : GOTO : x\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(dump(&log)[0], "fields:DELAY:DELAY|7");
    }

    #[test]
    fn delay_prefix_uses_dotnet_integer_grammar() {
        // `int.TryParse` padding is IsWhite-only and trailing
        // NULs are tolerated (TrailingZeros): an NBSP-padded
        // prefix is NOT a delay (whole line unknown), while a
        // NUL-terminated or long-zero-padded one is. Rust
        // `trim()` + `parse::<i32>()` got both backwards.
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with("\u{A0}100 : DELAY\n", &f).unwrap();
        assert!(cmds.is_empty());
        let cmds = parse_commands_with("100\0 : DELAY\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        let long_zero = format!("{}100 : DELAY\n", "0".repeat(60));
        let cmds = parse_commands_with(&long_zero, &f).unwrap();
        assert_eq!(cmds.len(), 1);
        // -0 is a consumed nonpositive prefix, like 0.
        let cmds = parse_commands_with("-0 : DELAY\n", &f).unwrap();
        assert!(cmds.is_empty());
    }

    // -- bare keywords, trailing " :" strip, field split --------------------

    #[test]
    fn bare_keyword_check_runs_before_trailing_colon_strip() {
        let log = new_log();
        let f = std_factories(&log);
        // `ENDIF :` -> not a bare match; after strip it is `ENDIF` which has
        // no field keyword -> null. Only the real `ENDIF` parses.
        let cmds = parse_commands_with("ENDIF\nENDIF :\nELSE :\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(dump(&log), vec!["bare:ENDIF"]);
    }

    #[test]
    fn trailing_space_colon_stripped_once_before_split() {
        let log = new_log();
        let f = std_factories(&log);
        // `DELAY : 500 :` -> strip -> `DELAY : 500`.
        let cmds = parse_commands_with("DELAY : 500 :\n", &f).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(dump(&log), vec!["fields:DELAY:DELAY|500"]);
    }

    #[test]
    fn command_keyword_case_and_padding_variants_parse() {
        // Hand-authored lines: a lowercase or padded command
        // keyword used to match nothing and the whole command was
        // silently dropped on load (a trailing space after ENDIF
        // broke the IF structure; `goto : top` never jumped) —
        // the same silent-default trap the mouse/WAIT mode fields
        // already tolerate. The factory must see the canonical
        // keyword (and canonical fields[0]), payloads verbatim.
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with(
            "goto : top\nGOTO  : top\n goto : top\nmouse : 1 : 2 : Click\nMOUSE : 1 : 2 : Click\ntype  text : hi\nendif\nENDIF \n exit  loop\nlabel : top\ncomment : hi\n100 : delay\n",
            &f,
        )
        .unwrap();
        assert_eq!(cmds.len(), 12);
        assert_eq!(
            dump(&log),
            vec![
                "fields:GOTO:GOTO|top",
                "fields:GOTO:GOTO|top",
                "fields:GOTO:GOTO|top",
                "fields:Mouse:Mouse|1|2|Click",
                "fields:Mouse:Mouse|1|2|Click",
                "fields:TYPE TEXT:TYPE TEXT|hi",
                "bare:ENDIF",
                "bare:ENDIF",
                "bare:EXIT LOOP",
                "prefix:LABEL:top",
                "prefix:COMMENT:hi",
                "fields:DELAY:DELAY|100",
            ]
        );
        // Unknown commands still skip, and the bare-before-strip
        // quirk is unchanged: `ENDIF :` is not an ENDIF.
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with("ENDIF :\nNOT A COMMAND : x\n", &f).unwrap();
        assert!(cmds.is_empty());
        assert!(dump(&log).is_empty());
    }

    #[test]
    fn fields_are_passed_raw_with_escapes_untouched() {
        let log = new_log();
        let f = std_factories(&log);
        parse_commands_with("TYPE TEXT : a{#crlf#}b :: c\n", &f).unwrap();
        // mcr does NOT unescape — factories apply unescape_text themselves.
        assert_eq!(
            dump(&log),
            vec!["fields:TYPE TEXT:TYPE TEXT|a{#crlf#}b :: c"]
        );
    }

    #[test]
    fn empty_trailing_field_after_strip() {
        let log = new_log();
        let f = std_factories(&log);
        // `GOTO :` -> strip trailing " :" -> `GOTO` -> single field.
        parse_commands_with("GOTO :\n", &f).unwrap();
        assert_eq!(dump(&log), vec!["fields:GOTO:GOTO"]);
    }

    // -- LABEL / COMMENT prefix quirks --------------------------------------

    #[test]
    fn label_comment_prefix_substring_offsets() {
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with("LABEL : start\nCOMMENT : hello world\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        // `LABEL : ` is 8 chars, `COMMENT : ` is 10 — payload keeps the rest.
        assert_eq!(
            dump(&log),
            vec!["prefix:LABEL:start", "prefix:COMMENT:hello world"]
        );
    }

    #[test]
    fn label_comment_no_separator_still_prefix_match() {
        let log = new_log();
        let f = std_factories(&log);
        parse_commands_with("LABEL:no_space\nCOMMENT:no_space\n", &f).unwrap();
        // Substring(8)/Substring(10) eat into the payload — verbatim quirk.
        assert_eq!(
            dump(&log),
            vec!["prefix:LABEL:_space", "prefix:COMMENT:_space"]
        );
    }

    #[test]
    fn bare_label_and_comment_are_errors() {
        let log = new_log();
        let f = std_factories(&log);
        // `LABEL` (5 chars) / `COMMENT` (7 chars) < Substring offsets -> throw.
        for line in ["LABEL", "COMMENT"] {
            let err = expect_err(parse_commands_with(line, &f));
            assert_eq!(err.line, 1);
            assert!(err.message.contains("Substring"), "{}", err.message);
        }
    }

    #[test]
    fn goto_is_not_a_prefix_match() {
        let log = new_log();
        let f = std_factories(&log);
        // `GOTO:no_space` is not a LABEL-style prefix match (the
        // payload is not eaten into) — the bare colon is the field
        // separator, so the label survives whole. A keyword glued
        // to more letters (`GOTOX:`) still matches nothing.
        let cmds = parse_commands_with("GOTO:no_space\nGOTO : ok\nGOTOX:no\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            dump(&log),
            vec!["fields:GOTO:GOTO|no_space", "fields:GOTO:GOTO|ok"]
        );
    }

    // -- errors -------------------------------------------------------------

    #[test]
    fn factory_error_aborts_with_line_number() {
        let log = new_log();
        let mut bad = Mock::new(&[], &[], &["Mouse"], &log);
        bad.fail = true;
        let f: Vec<Box<dyn CommandParser>> = vec![Box::new(bad)];
        let err = expect_err(parse_commands_with(
            "ENDIF-ish unknown\nMouse : 1 : 2 : Click\n",
            &f,
        ));
        assert_eq!(err.line, 2);
        assert_eq!(err.line_text, "Mouse : 1 : 2 : Click");
        assert_eq!(err.message, "mock int.Parse failure");
    }

    #[test]
    fn parse_error_display_truncates_huge_line_and_message() {
        // A corrupt mega-line must not flood stderr/dialogs: both the
        // message (which embeds the bad field) and the raw line are
        // capped in Display, while the struct fields stay verbatim.
        let huge = format!("DELAY : {}", "9".repeat(100_000));
        let err = ParseError {
            line: 3,
            line_text: huge.clone(),
            message: format!("int.Parse(`{}`)", "9".repeat(100_000)),
        };
        let shown = err.to_string();
        assert!(
            shown.len() < 500,
            "display is bounded: {} bytes",
            shown.len()
        );
        assert!(shown.contains("(line 3,"), "{shown}");
        assert!(shown.contains("chars total"), "{shown}");
        assert_eq!(err.line_text, huge);
        // Short errors render exactly as before.
        let err = ParseError {
            line: 2,
            line_text: "DELAY : abc".to_string(),
            message: "int.Parse(`abc`)".to_string(),
        };
        assert_eq!(err.to_string(), "int.Parse(`abc`) (line 2, `DELAY : abc`)");
    }

    #[test]
    fn missing_delay_parser_is_an_error() {
        let log = new_log();
        // No factory claims `DELAY`.
        let f: Vec<Box<dyn CommandParser>> = vec![Box::new(Mock::new(&[], &[], &["Mouse"], &log))];
        let err = expect_err(parse_commands_with("100 : Mouse : 1 : 2 : Click\n", &f));
        assert!(err.message.contains("DELAY"));
    }

    // -- PLAY MACRO marker ---------------------------------------------------

    #[test]
    fn play_macro_filename_marker_survives_detailed_parse() {
        let log = new_log();
        let mut pm = Mock::new(&[], &[], &["PLAY MACRO"], &log);
        pm.play_file = true;
        let f: Vec<Box<dyn CommandParser>> = vec![Box::new(pm)];
        let detailed = parse_commands_detailed_with("PLAY MACRO : sub.mcr\n", &f).unwrap();
        assert_eq!(detailed.len(), 1);
        assert_eq!(detailed[0].play_macro_file.as_deref(), Some("sub.mcr"));
        // The plain variant drops the marker but keeps the command.
        let plain = parse_commands_with("PLAY MACRO : sub.mcr\n", &f).unwrap();
        assert_eq!(plain.len(), 1);
    }

    // -- parse_line / parse_command_string -----------------------------------

    #[test]
    fn parse_line_returns_delay_and_command() {
        let log = new_log();
        let f = std_factories(&log);
        let parsed = parse_line("250 : GOTO : loop", &f).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].play_macro_file, None);
        assert_eq!(
            dump(&log),
            vec!["fields:DELAY:DELAY|250", "fields:GOTO:GOTO|loop"]
        );
    }

    #[test]
    fn parse_line_blank_and_unknown_yield_empty() {
        let log = new_log();
        let f = std_factories(&log);
        assert!(parse_line("   ", &f).unwrap().is_empty());
        assert!(parse_line("WHO KNOWS", &f).unwrap().is_empty());
    }

    #[test]
    fn parse_command_string_has_no_delay_prefix() {
        let log = new_log();
        let f = std_factories(&log);
        // CreateFromCommandString does NOT strip `<int> : ` prefixes —
        // `100 : GOTO : x` is just fields [`100`, `GOTO`, `x`] -> unknown.
        assert!(parse_command_string("100 : GOTO : x", &f)
            .unwrap()
            .is_none());
        let p = parse_command_string("GOTO : x", &f).unwrap().unwrap();
        assert_eq!(p.play_macro_file, None);
        assert_eq!(dump(&log), vec!["fields:GOTO:GOTO|x"]);
    }

    #[test]
    fn line_start_boms_stripped_at_every_parse_entry() {
        // Already-decoded text (clipboard/import/concatenated files)
        // handed straight to a parser gets the byte-decode path's
        // line-start U+FEFF strip at every public entry point;
        // payload U+FEFF and non-line-start U+FEFF are kept.
        let log = new_log();
        let f = std_factories(&log);
        // Whole-text entries, incl. the explicit-factory variants.
        let cmds = parse_commands_with(
            "\u{FEFF}DELAY : 5\n\u{FEFF}\u{FEFF}ENDIF\r\u{FEFF}LABEL : x\n",
            &f,
        )
        .unwrap();
        assert_eq!(cmds.len(), 3);
        assert_eq!(
            dump(&log),
            vec!["fields:DELAY:DELAY|5", "bare:ENDIF", "prefix:LABEL:x"]
        );
        let log = new_log();
        let f = std_factories(&log);
        let detailed = parse_commands_detailed_with("DELAY : 5\r\n\u{FEFF}DELAY : 6", &f).unwrap();
        assert_eq!(detailed.len(), 2);
        let cmds = parse_multiline_with("\u{FEFF}DELAY : 5\n\u{FEFF}ENDIF\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        // Single-line entries.
        let log = new_log();
        let f = std_factories(&log);
        assert_eq!(parse_line("\u{FEFF}100 : DELAY : 6", &f).unwrap().len(), 2);
        assert!(parse_command_string("\u{FEFF}GOTO : x", &f)
            .unwrap()
            .is_some());
        assert_eq!(
            dump(&log),
            vec![
                "fields:DELAY:DELAY|100",
                "fields:DELAY:DELAY|6",
                "fields:GOTO:GOTO|x"
            ]
        );
        // Payload U+FEFF is verbatim; a U+FEFF after leading spaces
        // or after a delay prefix is not at a line start and stays
        // (that command remains unknown, the delay still emits).
        let log = new_log();
        let f = std_factories(&log);
        let cmds = parse_commands_with(
            "TYPE TEXT : \u{FEFF}hi\n \u{FEFF}DELAY : 6\n100 : \u{FEFF}DELAY : 7\n",
            &f,
        )
        .unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            dump(&log),
            vec![
                "fields:TYPE TEXT:TYPE TEXT|\u{FEFF}hi",
                "fields:DELAY:DELAY|100"
            ]
        );
        // The strip follows each entry's line definition: the
        // multiline segments split on `\n` only and the
        // single-line entries take one already-split line, so a
        // U+FEFF after a lone `\r` there is payload, kept
        // verbatim — while segment/line starts still strip.
        let log = new_log();
        let f = std_factories(&log);
        let cmds =
            parse_multiline_with("\u{FEFF}COMMENT : a\r\u{FEFF}b\n\u{FEFF}ENDIF\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            parse_line("\u{FEFF}COMMENT : a\r\u{FEFF}b", &f)
                .unwrap()
                .len(),
            1
        );
        assert!(parse_command_string("COMMENT : a\n\u{FEFF}b", &f)
            .unwrap()
            .is_some());
        assert_eq!(
            dump(&log),
            vec![
                "prefix:COMMENT:a\r\u{FEFF}b",
                "bare:ENDIF",
                "prefix:COMMENT:a\r\u{FEFF}b",
                "prefix:COMMENT:a\n\u{FEFF}b"
            ]
        );
    }

    // -- multiline variant ----------------------------------------------------

    #[test]
    fn multiline_keeps_cr_and_has_no_delay_prefix() {
        let log = new_log();
        let f = std_factories(&log);
        // `100 : GOTO : x` stays a single unknown line (no prefix strip);
        // The reference `ReadCommandsFromMultilineString` does NOT trim:
        // the `GOTO : y\r` segment keeps its `\r` inside `array[1]`
        // (fields payload `y\r`), while `DELAY : 5` (LF-terminated, no
        // `\r`) still parses as a field command — `int.Parse` accepts
        // trailing whitespace either way.
        let cmds = parse_multiline_with("100 : GOTO : x\nGOTO : y\r\nDELAY : 5\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            dump(&log),
            vec!["fields:GOTO:GOTO|y\r", "fields:DELAY:DELAY|5"]
        );
    }

    #[test]
    fn multiline_cr_is_keyword_padding_not_payload() {
        let log = new_log();
        let f = std_factories(&log);
        // Segments keep their raw `\r` (payload fields above), but
        // for the keyword match it is padding: a CRLF-pasted
        // `ENDIF\r` closes the IF instead of being silently
        // dropped, exactly like a trailing space in a file.
        let cmds = parse_multiline_with("\n   \nENDIF\r\nENDIF\n", &f).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(dump(&log), vec!["bare:ENDIF", "bare:ENDIF"]);
    }

    // -- fixture corpus smoke tests -------------------------------------------

    #[test]
    fn fixture_16_malformed_edge_line_level_outcomes() {
        let log = new_log();
        let f = std_factories(&log);
        let text = include_str!("../../../tests/fixtures/mcr/16-malformed-edge.mcr");
        // Field-level validation lives in the real factories; with mocks we
        // assert only the LINE-LEVEL outcomes from the manifest. (Bare
        // `DELAY`/`GOTO` reach their factories as single-field matches — the
        // real factories throw on the missing `array[1]`; mocks accept.)
        for (i, line) in text.lines().enumerate() {
            let n = i + 1;
            match n {
                // blank/whitespace-only -> nothing
                1..=3 => assert!(parse_line(line, &f).unwrap().is_empty(), "line {n}"),
                // BOGUS/UNKNOWNKEYWORD -> null (unknown names still skip)
                4..=5 => assert!(parse_line(line, &f).unwrap().is_empty(), "line {n}"),
                // mouse/MOUSE/leading-space Keyboard -> keyword
                // case/padding variants reach their factories
                6..=9 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                // ENDIF : / ELSE : -> null (bare check before strip)
                10..=11 => assert!(parse_line(line, &f).unwrap().is_empty(), "line {n}"),
                // bare DELAY / GOTO -> routed to factories (real ones throw
                // on missing array[1]); bare LABEL / COMMENT -> Substring error
                12 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                13..=14 => assert!(parse_line(line, &f).is_err(), "line {n}"),
                15 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                // `Mouse : 1 : 2 : Wheel` / `... BogusEvent ...` -> fields
                // reach the Mouse factory (mock accepts; real one throws on
                // missing delta / falls back on unknown event).
                16..=17 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                // DELAY : abc / DELAY : 500 : 0 -> routed to DELAY factory
                18..=19 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                // FIND PIXEL / C10 / notanumber / REPEAT : x -> unclaimed kw
                20..=23 => assert!(parse_line(line, &f).unwrap().is_empty(), "line {n}"),
                // WAIT FOR USER / SET CLIPBOARD -> unclaimed kw -> null
                24..=25 => assert!(parse_line(line, &f).unwrap().is_empty(), "line {n}"),
                // `100 : NOT A REAL COMMAND` -> delay only
                26 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                // overflow prefix -> whole line unknown -> null
                27 => assert!(parse_line(line, &f).unwrap().is_empty(), "line {n}"),
                // `DELAY : 50 : 1` -> DELAY fields -> 1 command
                28 => assert_eq!(parse_line(line, &f).unwrap().len(), 1, "line {n}"),
                _ => panic!("unexpected line {n}"),
            }
        }
    }

    #[test]
    fn fixture_01_delays_prefix_behaviour() {
        let log = new_log();
        let f = std_factories(&log);
        let text = include_str!("../../../tests/fixtures/mcr/01-delays.mcr");
        let _ = parse_commands_with(text, &f).unwrap();
        let entries = dump(&log);
        // `100 : MOUSE ...` -> delay 100 emitted, `MOUSE` (uppercase) unknown.
        // `250 : Keyboard ...` -> delay 250 + Keyboard fields.
        assert!(entries.contains(&"fields:DELAY:DELAY|100".to_string()));
        assert!(entries.contains(&"fields:DELAY:DELAY|250".to_string()));
        assert!(entries.contains(&"fields:Keyboard:Keyboard|Enter|KeyPress".to_string()));
        // `500 : DELAY` -> single delay 500 (plus the plain `DELAY : 500`
        // lines); `0 : DELAY`/`-5 : DELAY` are consumed with no dispatch —
        // covered by `delay_prefix_delay_remainder_consumes_line`.
        assert!(entries.contains(&"fields:DELAY:DELAY|500".to_string()));
    }

    #[test]
    fn fixture_15_compiled_exe_trailer_parses_to_null() {
        let log = new_log();
        let f = std_factories(&log);
        let text = include_str!("../../../tests/fixtures/mcr/15-compiled-exe-trailer.mcr");
        let cmds = parse_commands_with(text, &f).unwrap();
        // DELAY:500, Mouse, Keyboard, TYPE TEXT -> 4 commands; trailer -> null.
        assert_eq!(cmds.len(), 4);
        assert!(!dump(&log).iter().any(|e| e.contains("abortkey")));
    }

    #[test]
    fn parse_command_cap_fails_at_offending_line() {
        // A many-line file must fail with a clear error at the line
        // that crosses the cap instead of allocating commands
        // without bound (small cap via the seam, no huge input).
        let log = new_log();
        let f = std_factories(&log);
        let text = "ENDIF\nENDIF\nENDIF\nENDIF\n";
        assert_eq!(
            parse_commands_detailed_capped(text, &f, 4).unwrap().len(),
            4
        );
        let err = expect_err(parse_commands_detailed_capped(text, &f, 3));
        assert_eq!(err.line, 4);
        assert!(err.message.contains("more than 3 commands"), "{err}");
        let err = expect_err(parse_multiline_capped(text, &f, 3));
        assert_eq!(err.line, 4);
        assert!(err.message.contains("more than 3 commands"), "{err}");
    }

    #[test]
    fn read_macro_file_cap_rejects_oversized_file() {
        let path = std::env::temp_dir().join(format!(
            "omr-mcr-cap-{}-{}.mcr",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "ENDIF\n".repeat(20)).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        let err = read_text_csharp_capped(std::path::Path::new(&path_str), 10).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("too large"), "{err}");
        assert!(read_text_csharp_capped(std::path::Path::new(&path_str), 1_000).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    /// The path can be swapped between the caller's metadata probe
    /// and the open (a sync tool or stray cleanup racing an open):
    /// the loader that actually opens must not park on a FIFO with
    /// no writer. Exercised through the capped seam, which is where
    /// the open happens — the public wrapper's probe saw a regular
    /// file a moment ago in the swap case.
    #[cfg(unix)]
    #[test]
    fn read_macro_file_swapped_to_fifo_fails_fast() {
        let dir = std::env::temp_dir().join(format!(
            "omr-mcr-fifo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("macro.mcr");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let result = read_text_csharp_capped(&fifo, MAX_MACRO_FILE_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
        let err = result.expect_err("FIFO must be rejected, not read");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    /// A character device swapped in the same way (`/dev/null`
    /// reads as an empty macro, a terminal waits for input) is
    /// rejected from the opened file, not read.
    #[cfg(unix)]
    #[test]
    fn read_macro_file_swapped_to_device_fails_fast() {
        let err = read_text_csharp_capped(std::path::Path::new("/dev/null"), MAX_MACRO_FILE_BYTES)
            .expect_err("device must be rejected, not read");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    /// Windows has no FIFO nodes, but a named pipe
    /// (`\\.\pipe\...`) or character device (`CON`, `COM1`, ...)
    /// named as a macro is the same hang: `std` metadata calls
    /// both `is_file()` there (only directories and symlinks are
    /// not), so the opened-file judge must classify the handle's
    /// `GetFileType` itself. Pure so the table runs on Linux;
    /// values are the Win32 `FILE_TYPE_*` constants, with the
    /// `FILE_TYPE_REMOTE` bit masked off a remote disk.
    #[test]
    fn windows_file_type_only_disk_is_regular() {
        assert!(windows_file_type_is_regular_disk(0x0001)); // DISK
        assert!(windows_file_type_is_regular_disk(0x8001)); // REMOTE|DISK
        assert!(!windows_file_type_is_regular_disk(0x0000)); // UNKNOWN
        assert!(!windows_file_type_is_regular_disk(0x0002)); // CHAR (CON/COM/NUL)
        assert!(!windows_file_type_is_regular_disk(0x0003)); // PIPE (named pipe)
        assert!(!windows_file_type_is_regular_disk(0x8002)); // REMOTE|CHAR
        assert!(!windows_file_type_is_regular_disk(0x8003)); // REMOTE|PIPE
        assert!(!windows_file_type_is_regular_disk(0x8000)); // REMOTE alone
        assert!(!windows_file_type_is_regular_disk(0x0004)); // unassigned
    }

    #[test]
    fn read_macro_file_directory_and_missing_errors() {
        let err = read_text_csharp_path(&std::env::temp_dir())
            .expect_err("directory must be rejected, not read");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let missing = std::env::temp_dir().join(format!(
            "omr-mcr-missing-{}-{}.mcr",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let err = read_text_csharp_path(&missing).expect_err("missing file must error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// A symlink to a regular macro still loads (the opened file is
    /// judged, and following the link lands on a regular file).
    #[cfg(unix)]
    #[test]
    fn read_macro_file_symlink_to_regular_still_loads() {
        let dir = std::env::temp_dir().join(format!(
            "omr-mcr-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.mcr");
        std::fs::write(&target, "ENDIF\n").unwrap();
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let text = read_text_csharp_path(&link);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(text.unwrap(), "ENDIF\n");
    }

    #[test]
    fn truncate_error_text_never_splits_grapheme_cluster() {
        // The 160-char head budget must back off to a grapheme
        // boundary: a cluster straddling the cut drops whole
        // instead of leaving half of it against the ellipsis.
        // Combining sequence: base at char 160, mark at 161.
        let s = format!("{}e\u{301}{}", "a".repeat(159), "b".repeat(10));
        assert_eq!(
            truncate_error_text(&s),
            format!("{}… (171 chars total)", "a".repeat(159))
        );
        // Regional-indicator pair: first indicator at char 160.
        let s = format!("{}\u{1f1fb}\u{1f1f3}{}", "a".repeat(159), "b".repeat(10));
        assert_eq!(
            truncate_error_text(&s),
            format!("{}… (171 chars total)", "a".repeat(159))
        );
        // ZWJ sequence: the cut would land right after the joiner.
        let s = format!(
            "{}\u{1f468}\u{200d}\u{1f469}{}",
            "a".repeat(158),
            "b".repeat(10)
        );
        assert_eq!(
            truncate_error_text(&s),
            format!("{}… (171 chars total)", "a".repeat(158))
        );
        // Flag tag sequence: the cut would keep the base plus one
        // invisible tag char and drop the rest.
        let s = format!(
            "{}\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}{}",
            "a".repeat(158),
            "b".repeat(10)
        );
        assert_eq!(
            truncate_error_text(&s),
            format!("{}… (175 chars total)", "a".repeat(158))
        );
        // A cluster ending exactly at the budget is kept whole,
        // and plain text keeps the exact 160-char head.
        let s = format!("{}e\u{301}{}", "a".repeat(158), "b".repeat(10));
        assert_eq!(
            truncate_error_text(&s),
            format!("{}e\u{301}… (170 chars total)", "a".repeat(158))
        );
        assert_eq!(
            truncate_error_text(&"a".repeat(200)),
            format!("{}… (200 chars total)", "a".repeat(160))
        );
        assert_eq!(truncate_error_text("short"), "short");
    }
}
