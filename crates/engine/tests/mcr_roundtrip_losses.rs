//! `.mcr` round-trip data-loss audit (w2 F1–F4 + DELAY dormant tail).
//!
//! F1–F3 were writer/parser asymmetries where the parser already
//! supported the escaped/flag form but `to_line()` dropped it, so
//! save→load silently rewrote the command. Those are now FIXED and
//! pinned as round-trip regressions below. F4 (trailing `" :"` strip)
//! and the DELAY dormant tail remain documented format losses.

use openrecorder_engine::command::{EditDialogFields, SharedCommand};
use openrecorder_engine::commands::input::TypeTextCommand;
use openrecorder_engine::mcr;
use openrecorder_engine::mcr_write::serialize_commands;

fn parse_one(line: &str) -> SharedCommand {
    let cmds =
        mcr::parse_commands(line).unwrap_or_else(|e| panic!("{line:?} failed to parse: {e}"));
    assert_eq!(cmds.len(), 1, "{line:?} must parse to exactly one command");
    cmds.into_iter().next().unwrap()
}

/// `parse -> serialize -> re-parse`, returning the re-parsed command.
fn roundtrip(line: &str) -> SharedCommand {
    let first = parse_one(line);
    let serialized = serialize_commands(std::slice::from_ref(&first));
    parse_one(serialized.trim_end())
}

fn process_fields(cmd: &SharedCommand) -> (String, bool) {
    match cmd.lock().unwrap().edit_dialog_fields() {
        Some(EditDialogFields::ProcessName(f)) => (f.process_name, f.treat_as_regex),
        other => panic!("expected ProcessName dialog fields, got {other:?}"),
    }
}

fn window_fields(cmd: &SharedCommand) -> (String, bool) {
    match cmd.lock().unwrap().edit_dialog_fields() {
        Some(EditDialogFields::WindowCaption(f)) => (f.window_caption, f.treat_as_regex),
        other => panic!("expected WindowCaption dialog fields, got {other:?}"),
    }
}

fn set_clipboard_fields(cmd: &SharedCommand) -> (String, bool, String) {
    match cmd.lock().unwrap().edit_dialog_fields() {
        Some(EditDialogFields::SetClipboard(f)) => (f.text, f.prompt_for_value, f.prompt_text),
        other => panic!("expected SetClipboard dialog fields, got {other:?}"),
    }
}

fn plain_text(cmd: &SharedCommand) -> String {
    match cmd.lock().unwrap().edit_dialog_fields() {
        Some(EditDialogFields::PlainText(f)) => f.text,
        other => panic!("expected PlainText dialog fields, got {other:?}"),
    }
}

fn delay_fields(cmd: &SharedCommand) -> (i32, bool, i32) {
    match cmd.lock().unwrap().edit_dialog_fields() {
        Some(EditDialogFields::Delay(f)) => (
            f.pause_in_milliseconds,
            f.randomize,
            f.randomize_milliseconds,
        ),
        other => panic!("expected Delay dialog fields, got {other:?}"),
    }
}

/// w2 F3 (fixed): `IF PROCESS EXISTS` parses `TreatAsRegex` (field 2)
/// and `to_line()` now emits it — save→load keeps regex matching
/// instead of silently flipping it off.
#[test]
fn if_process_exists_regex_flag_survives_save() {
    let cmd = parse_one("IF PROCESS EXISTS : notepad : 1");
    assert_eq!(process_fields(&cmd), ("notepad".to_string(), true));
    assert_eq!(
        cmd.lock().unwrap().to_line(),
        "IF PROCESS EXISTS : notepad : 1"
    );
    let reloaded = roundtrip("IF PROCESS EXISTS : notepad : 1");
    assert_eq!(process_fields(&reloaded), ("notepad".to_string(), true));
    // Separator in the process name escapes symmetrically too.
    let reloaded = roundtrip("IF PROCESS EXISTS : a :: b : 1");
    assert_eq!(process_fields(&reloaded), ("a : b".to_string(), true));
}

/// w2 F1 (fixed): `SET CLIPBOARD` text containing literal `" : "` is
/// escaped on write like TYPE TEXT, matching the parser's full
/// unescape chain — save→load keeps text, flag and prompt aligned.
#[test]
fn set_clipboard_literal_separator_survives_reload() {
    let cmd = parse_one("SET CLIPBOARD : a :: b : 0 : note");
    assert_eq!(
        set_clipboard_fields(&cmd),
        ("a : b".to_string(), false, "note".to_string())
    );
    assert_eq!(
        cmd.lock().unwrap().to_line(),
        "SET CLIPBOARD : a :: b : 0 : note"
    );
    let reloaded = roundtrip("SET CLIPBOARD : a :: b : 0 : note");
    assert_eq!(
        set_clipboard_fields(&reloaded),
        ("a : b".to_string(), false, "note".to_string())
    );
}

/// w2 F2 (fixed): `IF WINDOW EXISTS` escapes the caption separator
/// like every other caption command, matching the parser's unescape —
/// a caption containing `" : "` and the regex flag both survive.
#[test]
fn if_window_exists_caption_separator_survives_reload() {
    let cmd = parse_one("IF WINDOW EXISTS : a :: b : 1");
    assert_eq!(window_fields(&cmd), ("a : b".to_string(), true));
    assert_eq!(
        cmd.lock().unwrap().to_line(),
        "IF WINDOW EXISTS : a :: b : 1"
    );
    let reloaded = roundtrip("IF WINDOW EXISTS : a :: b : 1");
    assert_eq!(window_fields(&reloaded), ("a : b".to_string(), true));
}

/// w2 F4: the parser strips one trailing `" :"` before splitting, so any
/// serialized line whose last field ends in literal `" :"` loses those
/// two chars on reparse (`escape_text` cannot repair it — it needs a
/// trailing space for `" : "`).
#[test]
fn trailing_separator_stripped_on_reload_like_csharp() {
    // A trailing `" :"` can only be built in-memory (e.g. typed in the
    // edit dialog): no parsed line can hold it, because `"foo : "` would
    // re-split and a bare `"foo :"` at end-of-line is stripped on parse.
    let cmd = mcr::shared_command(TypeTextCommand {
        text: "foo :".to_string(),
    });
    assert_eq!(plain_text(&cmd), "foo :");
    // `to_line` emits the trailing `" :"` with no trailing space — and
    // the re-parse strips it.
    assert_eq!(cmd.lock().unwrap().to_line(), "TYPE TEXT : foo :");
    let serialized = serialize_commands(std::slice::from_ref(&cmd));
    let reloaded = parse_one(serialized.trim_end());
    assert_eq!(plain_text(&reloaded), "foo");
}

/// ENG-11: `DELAY` with `Randomize=false` parses `RandomizeMilliseconds`
/// (`array[3]`, unguarded when `array.Length > 2`) but `to_line()` omits
/// the `: 0 : <ms>` tail — the specified `ToString` does the same
/// (w8-mcr-bytes diff taxonomy: "`DELAY : N : 0 : 0` -> `DELAY : N`").
/// The dropped value is behaviorally inert: `process()` passes
/// `randomize ? rand_ms : 0` to `pause()`, so playback is identical.
/// Found by extending the corpus round-trip signature with the dialog
/// fields (ENG-11) — the old `(name, describe, to_line)` signature was
/// blind to it, since `describe()` shows only the pause ms.
#[test]
fn delay_dormant_randomize_tail_dropped_on_save_like_csharp() {
    let cmd = parse_one("DELAY : 5 : 0 : 999");
    assert_eq!(delay_fields(&cmd), (5, false, 999));
    // `describe()` shows only the pause ms — the old corpus signature
    // could not see the dormant tail at all.
    assert_eq!(
        cmd.lock().unwrap().describe(),
        vec!["DELAY".to_string(), "5".to_string()]
    );
    assert_eq!(cmd.lock().unwrap().to_line(), "DELAY : 5");
    let reloaded = roundtrip("DELAY : 5 : 0 : 999");
    assert_eq!(delay_fields(&reloaded), (5, false, 0));
    // The randomizing form keeps its tail — only the dormant one drops.
    let cmd = parse_one("DELAY : 5 : 1 : 999");
    assert_eq!(delay_fields(&cmd), (5, true, 999));
    assert_eq!(cmd.lock().unwrap().to_line(), "DELAY : 5 : 1 : 999");
    let reloaded = roundtrip("DELAY : 5 : 1 : 999");
    assert_eq!(delay_fields(&reloaded), (5, true, 999));
}

/// Raw-field separator loss is format-inherent and deliberately NOT
/// escaped: raw fields store `" :: "` literally (fixtures
/// 35-escapes-raw-fields / 57-raw-fields-more), so adding
/// escape/unescape would change the meaning of existing files (a
/// file named `a :: b.txt` would load as `a : b.txt`), and joining
/// trailing fields on parse would break extra-fields-ignored
/// (fixtures 27/36). The edit dialogs reject `" : "` in these
/// fields instead; hand-edited lines keep the documented
/// truncation/shift below.
#[test]
fn raw_field_separator_loss_is_format_inherent() {
    // Literal " :: " survives verbatim in raw fields.
    let cmd = parse_one("DELETE FILE : a :: b.txt");
    assert_eq!(cmd.lock().unwrap().to_line(), "DELETE FILE : a :: b.txt");
    let cmd = parse_one("TYPE DATE : a :: b");
    assert_eq!(plain_text(&cmd), "a :: b");
    // TYPE DATE re-joins its tail (a format may contain " : ");
    // other commands ignore extra trailing fields.
    let cmd = parse_one("TYPE DATE : MM/dd/yyyy : extra-field-ignored");
    assert_eq!(plain_text(&cmd), "MM/dd/yyyy : extra-field-ignored");
    let cmd = parse_one("GOTO : target : extra1 : extra2");
    assert_eq!(cmd.lock().unwrap().to_line(), "GOTO : target");
    // A raw trailing value containing " : " truncates at the
    // separator — the loss the dialogs now prevent creating.
    let cmd = parse_one("OPEN WEBSITE : https://example.com/?q=a : b");
    assert_eq!(
        cmd.lock().unwrap().to_line(),
        "OPEN WEBSITE : https://example.com/?q=a"
    );
    // A raw middle value containing " : " shifts the tail fields:
    // REPEAT prompt text eats the random flag/upper limit slots.
    let cmd = parse_one("REPEAT : 5 : 1 : 0 : How many : times? : 1 : 9");
    assert_eq!(
        cmd.lock().unwrap().to_line(),
        "REPEAT : 0 : 1 : 0 : How many : 0 : 1"
    );
}

/// Lone-":" raw values and the paste/import paths.
///
/// Paste (`OnPaste`) and ImportMacro/open both feed text through the
/// same parser as file load, so no in-memory command can carry a raw
/// " : " the dialogs would reject: the separator truncates/shifts at
/// parse time (visible in the row immediately), and serialize ->
/// re-parse is then stable. The one value parse can never produce
/// but a dialog could store is a raw LAST field of exactly ":" —
/// its line ends in " : :", the trailing-" :" strip leaves a bare
/// keyword with a dangling colon, and the row vanishes. The dialogs
/// reject that; a lone ":" in a MIDDLE field re-splits to itself.
#[test]
fn lone_colon_raw_field_and_paste_import_parse_stability() {
    // Trailing lone ":" vanishes at parse (unknown line, skipped).
    for line in ["DELETE FILE : :", "GOTO : :", "TYPE DATE : :"] {
        let cmds = mcr::parse_commands(line).unwrap();
        assert_eq!(cmds.len(), 0, "{line:?} must parse to no command");
    }
    // Middle lone ":" round-trips verbatim.
    let reloaded = roundtrip("COPY FILE : : : c.txt");
    assert_eq!(reloaded.lock().unwrap().to_line(), "COPY FILE : : : c.txt");
    let reloaded = roundtrip("OPEN FILE : : : : : 0");
    assert_eq!(reloaded.lock().unwrap().to_line(), "OPEN FILE : : : : : 0");
    // Paste/import text with a raw separator truncates at parse;
    // what lands in the collection then survives save/reload
    // unchanged (no second, silent loss).
    let cmd = parse_one("DELETE FILE : a : b.txt");
    assert_eq!(cmd.lock().unwrap().to_line(), "DELETE FILE : a");
    let reloaded = roundtrip("DELETE FILE : a : b.txt");
    assert_eq!(reloaded.lock().unwrap().to_line(), "DELETE FILE : a");
    // LABEL/COMMENT are prefix fields: separator and lone colon
    // both survive parse -> serialize -> re-parse.
    let reloaded = roundtrip("LABEL : a : b");
    assert_eq!(reloaded.lock().unwrap().to_line(), "LABEL : a : b");
    let reloaded = roundtrip("LABEL : :");
    assert_eq!(reloaded.lock().unwrap().to_line(), "LABEL : :");
}
