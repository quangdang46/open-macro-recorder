//! `.mcr` round-trip data-loss audit (w2 F1–F4 + DELAY dormant tail).
//!
//! F1–F3 were writer/parser asymmetries where the parser already
//! supported the escaped/flag form but `to_line()` dropped it, so
//! save→load silently rewrote the command. Those are now FIXED and
//! pinned as round-trip regressions below. F4 (trailing `" :"` strip)
//! is fixed by the sacrificial-suffix writer for last fields. The
//! DELAY dormant tail and an interior `" : "` in a raw last field
//! whose loader does not re-join the tail remain documented format
//! losses (the edit dialogs refuse creating the latter).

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

/// w2 F4: the parser strips one trailing `" :"` before splitting, so a
/// last field ending in literal `" :"` (or a lone `":"`) used to lose
/// that tail on reparse. The writer now appends a sacrificial `" :"`
/// for the strip to consume, so the value reloads exactly — including
/// under an older parser, which strips the same suffix.
#[test]
fn trailing_separator_survives_reload_via_sacrificial_suffix() {
    let cmd = mcr::shared_command(TypeTextCommand {
        text: "foo :".to_string(),
    });
    assert_eq!(plain_text(&cmd), "foo :");
    assert_eq!(cmd.lock().unwrap().to_line(), "TYPE TEXT : foo : :");
    let serialized = serialize_commands(std::slice::from_ref(&cmd));
    let reloaded = parse_one(serialized.trim_end());
    assert_eq!(plain_text(&reloaded), "foo :");
    // A lone ":" gets the same suffix and no longer vanishes.
    let cmd = mcr::shared_command(TypeTextCommand {
        text: ":".to_string(),
    });
    assert_eq!(cmd.lock().unwrap().to_line(), "TYPE TEXT : : :");
    let serialized = serialize_commands(std::slice::from_ref(&cmd));
    let reloaded = parse_one(serialized.trim_end());
    assert_eq!(plain_text(&reloaded), ":");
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

/// Interior `" : "` in a raw last field whose loader does not
/// re-join the tail (`DELETE FILE`, `COPY FILE` destination,
/// `OPEN WEBSITE`, `RASCONNECT`) is format-inherent and deliberately
/// NOT encoded. Every candidate encoding breaks a compatibility
/// side: escaping to `" :: "` (or any novel marker spelling) would
/// change the meaning of existing files that store that spelling
/// literally (fixture 35-escapes-raw-fields: a file named
/// `a :: b.txt` would load as `a : b.txt`), and re-joining the tail
/// on load would change existing extra-fields-ignored lines
/// (fixtures 36/42) while a file written that way would truncate to
/// the prefix under an older parser — deleting, overwriting, opening
/// or dialling the prefix target instead of the named one. There is
/// no version header in the format to gate a new spelling on. The
/// edit dialogs therefore refuse an interior `" : "` in exactly
/// these four fields (pinned in the UI draft tests); a hand-edited
/// or pasted line truncates at parse time, visibly and stably, as
/// pinned below. Re-joined last fields (GOTO, PLAY MACRO,
/// IF FILE EXISTS, TYPE DATE/ENVIRONMENT, SET CLIPBOARD prompt,
/// RUN CSHARP, the escaped TYPE TEXT/MESSAGE BOX/IF MESSAGE) and
/// the LABEL/COMMENT prefix fields carry the interior separator
/// exactly and are not refused.
#[test]
fn raw_field_separator_loss_is_format_inherent() {
    // Literal " :: " survives verbatim in every raw field — the
    // spelling an escape would have to steal.
    for line in [
        "DELETE FILE : a :: b.txt",
        "COPY FILE : a :: b.txt : c :: d.txt",
        "OPEN WEBSITE : https://example.com/p?a=b&c=d :: literal",
        "RASCONNECT : VPN :: Connection",
        "TYPE DATE : a :: b",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
    }
    // Re-joined tails keep an interior separator (and what used to
    // read as ignored extra fields) verbatim; the anchored REPEAT
    // prompt re-joins between its fixed tail fields.
    for line in [
        "TYPE DATE : MM/dd/yyyy : HH:mm",
        "GOTO : target : extra1 : extra2",
        "REPEAT : 4 : 0 : 0 : a : b : c : 0 : 0",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
    }
    // The four non-re-joined last fields truncate at the interior
    // separator on load, and the truncated value is then stable
    // across save/reload (no second, silent loss).
    for (line, truncated) in [
        ("DELETE FILE : a : b.txt", "DELETE FILE : a"),
        (
            "COPY FILE : src.txt : dst : extra.txt",
            "COPY FILE : src.txt : dst",
        ),
        (
            "OPEN WEBSITE : https://example.com/?q=a : b",
            "OPEN WEBSITE : https://example.com/?q=a",
        ),
        ("RASCONNECT : VPN : Office", "RASCONNECT : VPN"),
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), truncated, "{line:?}");
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), truncated, "{line:?}");
    }
}

/// Lone-":" raw values and the paste/import paths.
///
/// Paste and import/open both feed text through the same parser as
/// file load, so no in-memory command can carry a raw interior
/// " : " the dialogs would reject: the separator truncates at parse
/// time (visible in the row immediately), and serialize -> re-parse
/// is then stable. A raw LAST field of exactly ":" (or ending in
/// " :") is stored with the writer's sacrificial " :" suffix and
/// reloads exactly; only a hand-written line without the suffix
/// still vanishes, as pinned below. A lone ":" in a MIDDLE field
/// re-splits to itself.
#[test]
fn lone_colon_raw_field_and_paste_import_parse_stability() {
    // Trailing lone ":" vanishes at parse (unknown line, skipped).
    for line in ["DELETE FILE : :", "GOTO : :", "TYPE DATE : :"] {
        let cmds = mcr::parse_commands(line).unwrap();
        assert_eq!(cmds.len(), 0, "{line:?} must parse to no command");
    }
    // The canonical sacrificial-suffix spelling of a lone ":" /
    // trailing " :" in each non-re-joined last field round-trips.
    for line in [
        "DELETE FILE : : :",
        "COPY FILE : a.txt : : :",
        "OPEN WEBSITE : https://example.com/?q=x : :",
        "RASCONNECT : : :",
    ] {
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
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

/// A middle text field ending in `" :"` can be loaded when the line
/// itself ends with the sacrificial `" :"` the loader strips: the
/// strip merges the tail into the text field and the following
/// fields take their defaults (caption/process with regex off,
/// OPEN FILE arguments, clipboard text, REPEAT prompt). Writing
/// the canonical tail after such a value (`... : Notepad : : 0`)
/// re-splits it on reload — the caption loses its trailing colon
/// and the command silently targets a different window/process/
/// file/text. The writer must instead re-emit the sacrificial
/// form (default tail omitted) so the loaded value reloads
/// exactly, like the last-field writer already does.
#[test]
fn middle_field_trailing_colon_survives_save() {
    for line in [
        "CLOSE WINDOW : Notepad : :",
        "SWITCH TO WINDOW : Notepad : :",
        "IF WINDOW EXISTS : Notepad : :",
        "IF WINDOW IN FOCUS : Notepad : :",
        "IF PROCESS EXISTS : notepad : :",
        "CLOSE WINDOW : a :: : :",
        "OPEN FILE : tool.exe : args : :",
        "OPEN FILE : tool.exe : :",
        "SET CLIPBOARD : text : :",
        "IF CLIPBOARD EQUALS : text : :",
        "REPEAT : 2 : 0 : 0 : prompt : :",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?}"
        );
    }
    // The loaded values really carry the trailing colon.
    assert_eq!(
        window_fields(&parse_one("CLOSE WINDOW : Notepad : :")),
        ("Notepad :".to_string(), false)
    );
    // Non-default tails and ordinary values keep the canonical form.
    for line in [
        "CLOSE WINDOW : Notepad : 1",
        "CLOSE WINDOW : Notepad : 0",
        "OPEN FILE : tool.exe : args : 1",
        "SET CLIPBOARD : text : 0 : note",
        "REPEAT : 2 : 0 : 0 : prompt : 0 : 0",
    ] {
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
    }
}

/// A caption/process name ending in `" :"` with a NON-default tail
/// (regex on, a WAIT timeout/mode, MOVE WINDOW's state/rect) has no
/// sacrificial form: the writer emits the canonical tail, which
/// merges the caption's trailing colon into the next field
/// (`... : Notepad : : 1` splits to caption `Notepad`, flag
/// `: 1`). Reloading used to lose the colon and flip the tail —
/// regex off, and WAIT FOR appear became disappear. The parser
/// must return the colon to the caption and read the tail value
/// after it, like the IF/SET CLIPBOARD colon-flag anchoring.
#[test]
fn caption_trailing_colon_with_non_default_tail_survives_save() {
    for line in [
        "CLOSE WINDOW : Notepad : : 1",
        "SWITCH TO WINDOW : Notepad : : 1",
        "IF WINDOW EXISTS : Notepad : : 1",
        "IF WINDOW IN FOCUS : Notepad : : 1",
        "IF PROCESS EXISTS : notepad : : 1",
        "WAIT FOR : Notepad : : appear : 5000 : 0",
        "WAIT FOR : Notepad : : disappear : 5000 : 1",
        "WAIT FOR PROCESS : notepad : : appear : 5000 : 0",
        "MOVE WINDOW : Notepad : : 1 : 0 : 10 : 20 : 300 : 200",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?}"
        );
    }
    // The loaded values really carry the trailing colon and tail.
    assert_eq!(
        window_fields(&parse_one("CLOSE WINDOW : Notepad : : 1")),
        ("Notepad :".to_string(), true)
    );
    assert_eq!(
        process_fields(&parse_one("IF PROCESS EXISTS : notepad : : 1")),
        ("notepad :".to_string(), true)
    );
    match parse_one("WAIT FOR : Notepad : : appear : 5000 : 0")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::WaitForWindow(f)) => {
            assert_eq!(f.window_caption, "Notepad :");
            assert!(f.exists, "appear must not flip to disappear");
            assert_eq!(f.pause_in_milliseconds, 5000);
            assert!(!f.treat_as_regex);
        }
        other => panic!("expected WaitForWindow dialog fields, got {other:?}"),
    }
}

/// A caption/process name containing the OVERLAPPING separator
/// `" : : "` (`a : : b`): the writer's escape replaces only the
/// first, non-overlapping `" : "`, so the written field still
/// carries a raw `" : "` (`a :: : b`) that re-splits on reload.
/// The parser used to read the caption from `fields[1]` alone —
/// truncating it to `a ::` — and read the flag/mode tail from the
/// shifted fields, flipping regex off and WAIT FOR appear to
/// disappear (MOVE WINDOW's state/rect shifted too). Like the
/// SET/IF CLIPBOARD anchoring, the tail must anchor to the last
/// fields and the caption re-join between, so the written line
/// reloads to the same command and re-saving is a fixed point.
#[test]
fn caption_overlapping_separator_survives_save() {
    for line in [
        "CLOSE WINDOW : a :: : b : 1",
        "SWITCH TO WINDOW : a :: : b : 1",
        "IF WINDOW EXISTS : a :: : b : 1",
        "IF WINDOW IN FOCUS : a :: : b : 1",
        "IF PROCESS EXISTS : a :: : b : 1",
        "WAIT FOR : a :: : b : appear : 5000 : 1",
        "WAIT FOR : a :: : b : disappear : 5000 : 0",
        "WAIT FOR PROCESS : a :: : b : appear : 5000 : 1",
        "MOVE WINDOW : a :: : b : 1 : 0 : 10 : 20 : 300 : 200",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?}"
        );
    }
    // The loaded values really carry the overlapping separator
    // and the un-shifted tail.
    assert_eq!(
        window_fields(&parse_one("CLOSE WINDOW : a :: : b : 1")),
        ("a : : b".to_string(), true)
    );
    assert_eq!(
        process_fields(&parse_one("IF PROCESS EXISTS : a :: : b : 1")),
        ("a : : b".to_string(), true)
    );
    match parse_one("WAIT FOR : a :: : b : appear : 5000 : 1")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::WaitForWindow(f)) => {
            assert_eq!(f.window_caption, "a : : b");
            assert!(f.exists, "appear must not flip to disappear");
            assert_eq!(f.pause_in_milliseconds, 5000);
            assert!(f.treat_as_regex);
        }
        other => panic!("expected WaitForWindow dialog fields, got {other:?}"),
    }
    match parse_one("MOVE WINDOW : a :: : b : 1 : 0 : 10 : 20 : 300 : 200")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::MoveWindow(f)) => {
            assert_eq!(f.window_caption, "a : : b");
            assert!(f.treat_as_regex);
            assert_eq!(f.state, 0);
            assert_eq!((f.rect.left, f.rect.top), (10, 20));
            assert_eq!((f.rect.width(), f.rect.height()), (300, 200));
        }
        other => panic!("expected MoveWindow dialog fields, got {other:?}"),
    }
    // Extra trailing fields after a canonical tail stay ignored,
    // as everywhere else in the format.
    assert_eq!(
        window_fields(&parse_one("CLOSE WINDOW : Notepad : 1 : extra")),
        ("Notepad".to_string(), true)
    );
}

/// `OPEN FILE` arguments are a raw middle field followed only by
/// the run-as-administrator flag (`0`/`1`), like SET CLIPBOARD's
/// text before its prompt flag. A separator inside the arguments
/// (hand-edited/pasted macro, e.g. `--title "a : b"`) shifted the
/// flag: the arguments truncated at the first `" : "` and the
/// next segment landed in the flag position, silently flipping
/// run-as-administrator off. A trailing `" :"` in the arguments
/// with the flag on merged its colon into the flag field the
/// same way. The parser must anchor the
/// flag to the last field and re-join the arguments between,
/// returning a merged colon to the field it came from, so the
/// written line reloads to the same command.
#[test]
fn open_file_arguments_separator_survives_save() {
    for line in [
        "OPEN FILE : tool.exe : --title a : b : 1",
        "OPEN FILE : tool.exe : --title a : b : c : 0",
        "OPEN FILE : tool.exe : args : : 1",
        "OPEN FILE : tool.exe : a : b : : 1",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?}"
        );
    }
    // The loaded values really carry the separator and the flag.
    match parse_one("OPEN FILE : tool.exe : --title a : b : 1")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::FileOpen(f)) => {
            assert_eq!(f.filename, "tool.exe");
            assert_eq!(f.arguments, "--title a : b");
            assert!(f.run_as_administrator);
        }
        other => panic!("expected FileOpen dialog fields, got {other:?}"),
    }
    // Canonical and short forms parse exactly as before, and
    // extra trailing fields after a positional flag stay ignored.
    for line in [
        "OPEN FILE : tool.exe : args : 1",
        "OPEN FILE : tool.exe : args : 0",
        "OPEN FILE : tool.exe :  : 0",
    ] {
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
    }
    match parse_one("OPEN FILE : tool.exe : args : 1 : extra")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::FileOpen(f)) => {
            assert_eq!(f.arguments, "args");
            assert!(f.run_as_administrator);
        }
        other => panic!("expected FileOpen dialog fields, got {other:?}"),
    }
}

/// `REPEAT` prompt text is a raw middle field followed by the
/// random flag/upper-limit tail. A prompt ending in `" :"` only
/// survives at the default tail (sacrificial form, pinned in
/// `middle_field_trailing_colon_survives_save`); with a non-default
/// tail the writer's canonical line merges the trailing colon into
/// the flag field (`... : prompt : : 1 : 5` splits to `prompt`,
/// `: 1`, `5`). Reloading used to lose the colon and flip random
/// repeats off — and with an interior separator too
/// (`a : b : : 1 : 5`) the merged `: 1` landed in the upper-limit
/// position, aborting the whole load. Like the caption and
/// OPEN FILE colon-flag anchoring, a `: 0`/`: 1` flag field must
/// return the colon to the prompt and read the flag after it, at
/// the canonical length and anchored to the last two fields.
#[test]
fn repeat_prompt_trailing_colon_with_non_default_tail_survives_save() {
    for line in [
        "REPEAT : 0 : 0 : 0 : prompt : : 1 : 5",
        "REPEAT : 2 : 0 : 0 : prompt : : 0 : 5",
        "REPEAT : 0 : 0 : 0 : a : b : : 1 : 5",
        "REPEAT : 2 : 0 : 0 : a : b : : 0 : 5",
    ] {
        let cmd = parse_one(line);
        assert_eq!(cmd.lock().unwrap().to_line(), line, "{line:?}");
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?}"
        );
    }
    // The loaded values really carry the trailing colon and tail.
    match parse_one("REPEAT : 0 : 0 : 0 : prompt : : 1 : 5")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::Repeat(f)) => {
            assert_eq!(f.prompt_text, "prompt :");
            assert!(f.random_number_repeats, "random must not flip off");
            assert_eq!(f.random_repeats_upper_limit, 5);
        }
        other => panic!("expected Repeat dialog fields, got {other:?}"),
    }
    // Extra trailing fields after the colon-flag tail stay ignored,
    // like after a canonical tail.
    match parse_one("REPEAT : 0 : 0 : 0 : prompt : : 1 : 5 : extra")
        .lock()
        .unwrap()
        .edit_dialog_fields()
    {
        Some(EditDialogFields::Repeat(f)) => {
            assert_eq!(f.prompt_text, "prompt :");
            assert!(f.random_number_repeats);
            assert_eq!(f.random_repeats_upper_limit, 5);
        }
        other => panic!("expected Repeat dialog fields, got {other:?}"),
    }
    // Canonical lines, extra trailing fields after a canonical
    // tail, and a prompt whose own segments spell a colon-flag
    // pair before the real tail all parse exactly as before (the
    // last anchors to the real tail and re-joins whole).
    for line in [
        "REPEAT : 0 : 0 : 0 : prompt : 1 : 5",
        "REPEAT : 2 : 0 : 0 : prompt : 0 : 0",
        "REPEAT : 0 : 0 : 0 : x : : 1 : 5 : 0 : 0",
    ] {
        let reloaded = roundtrip(line);
        assert_eq!(reloaded.lock().unwrap().to_line(), line, "{line:?}");
    }
    let reloaded = roundtrip("REPEAT : 3 : 0 : 0 : prompt : 0 : 0 : extra1 : extra2");
    assert_eq!(
        reloaded.lock().unwrap().to_line(),
        "REPEAT : 3 : 0 : 0 : prompt : 0 : 0"
    );
}

/// A caption/process name ending in the overlapping separator
/// `" : :"` (`a : :`) with a non-default tail: the literal line
/// loads exactly through the tail anchoring, but the writer's
/// plain escape (`a :: :`) merges its last colon into the flag/
/// mode field, so reload returned `a :: :` — a different window/
/// process than the macro named (CLOSE WINDOW would close it).
/// Like SET/IF CLIPBOARD, the writer must pick an encoding of
/// the same caption that parses back exact; standard encodings
/// stay byte-identical.
#[test]
fn caption_trailing_overlapping_separator_survives_save() {
    for line in [
        "CLOSE WINDOW : a : : : 1",
        "SWITCH TO WINDOW : a : : : 1",
        "IF WINDOW EXISTS : a : : : 1",
        "IF WINDOW IN FOCUS : a : : : 1",
        "IF PROCESS EXISTS : a : : : 1",
        "WAIT FOR : a : : : appear : 5000 : 1",
        "WAIT FOR PROCESS : a : : : disappear : 5000 : 0",
        "MOVE WINDOW : a : : : 1 : 0 : 10 : 20 : 300 : 200",
        // Interior overlapping separator plus a literal ` :: `:
        // the plain escape leaves the literal block for the
        // loader to unescape, changing the caption on reload.
        "CLOSE WINDOW : a : :: :: b : 1",
        // The sacrificial default-tail form has the same hazard
        // mirrored: a caption/text ending in ` :: :` reloads
        // through it as ` : :`, and a raw middle field ending
        // in ` : :` (OPEN FILE arguments, REPEAT prompt) splits
        // at its own overlapping separator. The canonical tail
        // reloads all of these exact through the anchoring.
        "CLOSE WINDOW : a :: : : 0",
        "WAIT FOR : a :: : : appear : 0 : 0",
        "SET CLIPBOARD : a :: : : 0 : Please enter the text to store in clipboard:",
        "IF CLIPBOARD EQUALS : a :: : : 0 : 0",
        "OPEN FILE : tool.exe : a : : : 0",
        "REPEAT : 2 : 0 : 0 : a : : : 0 : 0",
    ] {
        let cmd = parse_one(line);
        let reloaded = roundtrip(line);
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?} written as {:?}",
            cmd.lock().unwrap().to_line()
        );
        // Re-saving the reloaded command is a fixed point.
        assert_eq!(
            reloaded.lock().unwrap().to_line(),
            cmd.lock().unwrap().to_line(),
            "{line:?}"
        );
    }
    // The loaded values really carry the trailing overlapping
    // separator and the un-shifted tail.
    assert_eq!(
        window_fields(&parse_one("CLOSE WINDOW : a : : : 1")),
        ("a : :".to_string(), true)
    );
    assert_eq!(
        process_fields(&parse_one("IF PROCESS EXISTS : a : : : 1")),
        ("a : :".to_string(), true)
    );
}

/// The trailing-overlapping-separator hazard above is not limited
/// to short values: a caption / clipboard text over 512 chars
/// ending in `" : :"` loads exact through the tail anchoring, but
/// the writer's encoding search was skipped past 512 chars, so the
/// plain escape (`... :: :`) merged its last colon into the tail
/// field and reload returned a different caption/text. Long
/// values must get an encoding verified exact on parse-back too.
#[test]
fn long_middle_field_trailing_overlapping_separator_survives_save() {
    let long = "x".repeat(600);
    for line in [
        format!("CLOSE WINDOW : {long} : : : 1"),
        format!("WAIT FOR : {long} : : : appear : 5000 : 1"),
        format!("SET CLIPBOARD : {long} : : : 0 : Please enter the text to store in clipboard:"),
        format!("IF CLIPBOARD EQUALS : {long} : : : 0 : 0"),
        // Long caption with an interior overlapping separator
        // beside a literal ` :: ` (loaded caption ends
        // ` : : :: b`): the literal spelling does not unescape
        // to it, so this needs the right-greedy escape.
        format!("CLOSE WINDOW : {long} : :: :: b : 1"),
    ] {
        let cmd = parse_one(&line);
        let reloaded = roundtrip(&line);
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?} written as {:?}",
            cmd.lock().unwrap().to_line()
        );
        assert_eq!(
            reloaded.lock().unwrap().to_line(),
            cmd.lock().unwrap().to_line(),
            "{line:?}"
        );
    }
    // The loaded values really carry the long trailing separator.
    assert_eq!(
        window_fields(&parse_one(&format!("CLOSE WINDOW : {long} : : : 1"))),
        (format!("{long} : :"), true)
    );
    assert_eq!(
        set_clipboard_fields(&parse_one(&format!(
            "SET CLIPBOARD : {long} : : : 0 : Please enter the text to store in clipboard:"
        ))),
        (
            format!("{long} : :"),
            false,
            "Please enter the text to store in clipboard:".to_string()
        )
    );
}

/// A long caption/text carrying BOTH an interior `" : :: "`
/// (separator beside a literal block, which only the blocked
/// spelling preserves) and a trailing overlapping separator
/// `" : :"` (which only the literal spelling preserves) loads
/// exact from the mixed encoding, but past the 512-unit search
/// bound the writer only tried the literal spelling (the loader
/// unescapes its interior block, changing the value) and the
/// right-greedy escape (which blocks the trailing separator,
/// merging its last colon into the tail field) — so a plain
/// load/save cycle corrupted it. Short values already survive
/// via the encoding search; long ones must too.
#[test]
fn long_middle_field_mixed_separator_encoding_survives_save() {
    let long = "x".repeat(600);
    for line in [
        format!("CLOSE WINDOW : {long} :: :: b a : : : 1"),
        format!(
            "SET CLIPBOARD : {long} :: :: b a : : : 0 : Please enter the text to store in clipboard:"
        ),
        format!("IF CLIPBOARD EQUALS : {long} :: :: b a : : : 0 : 0"),
    ] {
        let cmd = parse_one(&line);
        let reloaded = roundtrip(&line);
        assert_eq!(
            format!("{:?}", reloaded.lock().unwrap().edit_dialog_fields()),
            format!("{:?}", cmd.lock().unwrap().edit_dialog_fields()),
            "{line:?} written as {:?}",
            cmd.lock().unwrap().to_line()
        );
        assert_eq!(
            reloaded.lock().unwrap().to_line(),
            cmd.lock().unwrap().to_line(),
            "{line:?}"
        );
    }
    // The loaded values really carry both separator shapes.
    assert_eq!(
        window_fields(&parse_one(&format!(
            "CLOSE WINDOW : {long} :: :: b a : : : 1"
        ))),
        (format!("{long} : :: b a : :"), true)
    );
    assert_eq!(
        set_clipboard_fields(&parse_one(&format!(
            "SET CLIPBOARD : {long} :: :: b a : : : 0 : Please enter the text to store in clipboard:"
        ))),
        (
            format!("{long} : :: b a : :"),
            false,
            "Please enter the text to store in clipboard:".to_string()
        )
    );
}
