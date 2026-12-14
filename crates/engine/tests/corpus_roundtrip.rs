//! Integration tests: the whole `.mcr` fixture corpus
//! (`tests/fixtures/mcr/*.mcr`, see `MANIFEST.md`) round-trips through the
//! serializer — `parse -> serialize -> re-parse` preserves every command's
//! `(command_name, describe, to_line, dialog_fields)` signature, and
//! serialization reaches a fixpoint. Intentional, documented normalizations
//! (delay-prefix folding, the compiled-EXE trailer, lossy `to_line`s) are
//! asserted per fixture below rather than duplicated from `mcr_write`'s
//! unit tests.
//!
//! The fourth signature element is the command's `edit_dialog_fields()`
//! (ENG-11): `describe()`/`to_line()` alone are blind to hidden flags —
//! e.g. `IF PROCESS EXISTS`'s `TreatAsRegex` is dropped by `to_line()`
//! (w2 F3, spec-faithful) and omitted by `describe()`, so the old
//! three-element signature could not see save→load flip it. The dialog
//! fields are the plain-data snapshot of every editable flag, so they
//! make that loss — and any future one — visible to this test.

use openrecorder_engine::command::{EditDialogFields, SharedCommand};
use openrecorder_engine::mcr::{self, ParseError};
use openrecorder_engine::mcr_write::{serialize_commands, serialize_commands_with_delay_prefixes};

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/mcr");

/// `(command_name, describe, to_line, dialog_fields)` per command — the
/// observable identity of a parsed command list. The dialog-fields
/// element is the `edit_dialog_fields()` snapshot (ENG-11): it carries
/// the hidden flags `describe()`/`to_line()` don't show.
fn signature(cmds: &[SharedCommand]) -> Vec<(String, Vec<String>, String, String)> {
    cmds.iter()
        .map(|c| {
            let c = c.lock().unwrap();
            (
                c.command_name().to_string(),
                c.describe(),
                c.to_line(),
                dialog_fingerprint(c.edit_dialog_fields()),
            )
        })
        .collect()
}

/// Compact rendering of a command's `edit_dialog_fields()` for the
/// round-trip signature. Image payloads are summarized by byte length:
/// the bytes themselves are already covered by `to_line` (base64), and a
/// decimal byte-list dump would drown any mismatch message.
fn dialog_fingerprint(fields: Option<EditDialogFields>) -> String {
    match fields {
        Some(EditDialogFields::FindImage(f)) => format!(
            "FindImage(len={:?}, fg={}, sim={}, region={:?})",
            f.image_bytes.as_ref().map(Vec::len),
            f.foreground_window_only,
            f.similarity,
            f.search_region
        ),
        Some(EditDialogFields::IfImage(f)) => format!(
            "IfImage(len={:?}, pos={}, sim={}, not_found={}, region={:?})",
            f.image_bytes.as_ref().map(Vec::len),
            f.position_mouse_to_img,
            f.similarity,
            f.not_found,
            f.search_region
        ),
        other => format!("{other:?}"),
    }
}

/// `(process_name, treat_as_regex)` of an `IF PROCESS EXISTS` command,
/// via its dialog fields.
fn process_name_fields(cmd: &SharedCommand) -> (String, bool) {
    match cmd.lock().unwrap().edit_dialog_fields() {
        Some(EditDialogFields::ProcessName(f)) => (f.process_name, f.treat_as_regex),
        other => panic!("expected ProcessName dialog fields, got {other:?}"),
    }
}

/// `(pause_ms, randomize, randomize_ms)` of a `DELAY` command, via its
/// dialog fields.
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

/// Indices of commands whose stored state is dropped by `to_line()` in a
/// documented spec-faithful way, so the extended signature differs there
/// after save→load. Two shapes (both behaviorally inert — the dropped
/// value is never consumed while its gate is off):
/// * `IF PROCESS EXISTS` with `TreatAsRegex` set (w2 F3): `to_line()`
///   drops the flag entirely; save→load flips regex matching.
/// * `DELAY` with `Randomize=false` and `RandomizeMilliseconds != 0`
///   (w8-mcr-bytes diff taxonomy): `to_line()` omits the `: 0 : <ms>`
///   tail; the parser still reads it (`array.Length > 2`), so a
///   hand-written `DELAY : 5 : 0 : 999` loads 999 and saves `DELAY : 5`.
///   `process()` passes `randomize ? rand_ms : 0`, so the dropped value
///   never affects playback.
/// They are excluded from the strict comparison below and asserted
/// separately (same payload, only the dormant value cleared) instead of
/// being silently invisible.
fn dormant_loss_indices(cmds: &[SharedCommand]) -> Vec<usize> {
    cmds.iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let c = c.lock().unwrap();
            match c.edit_dialog_fields() {
                Some(EditDialogFields::ProcessName(f))
                    if c.command_name() == "IF PROCESS EXISTS" && f.treat_as_regex =>
                {
                    Some(i)
                }
                Some(EditDialogFields::Delay(f))
                    if !f.randomize && f.randomize_milliseconds != 0 =>
                {
                    Some(i)
                }
                _ => None,
            }
        })
        .collect()
}

/// Fixtures whose parse aborts at the first bad line — covered by the
/// malformed/edge-errors abort tests, skipped by the whole-corpus sweeps.
const ABORT_FIXTURES: &[&str] = &[
    "16-malformed-edge.mcr",
    "21-edge-errors.mcr",
    "59-parse-error-edges.mcr",
    // W4 fuzz fixtures (audit/fixtures-proposals, proposals 70-83) whose
    // first unparseable line aborts the whole-file parse — each is covered
    // by a dedicated per-line/abort test in `mcr_parse.rs` /
    // `fuzz_fixtures.rs`.
    "70-fuzz-culture-ignorable.mcr", // line 9: int.Parse on U+00AD coord
    "71-fuzz-enumparse-events.mcr",  // line 2: Wheel event missing tail
    "72-fuzz-image-payloads.mcr",    // line 1: FIND IMAGE field arity
    "75-fuzz-int-forms.mcr",         // line 9: `DELAY : ++5`
    "76-fuzz-field-counts.mcr",      // line 1: bare `DELAY`
    "77-fuzz-coord-prefixes.mcr",    // line 1: `Mouse : R :  : ...`
    "78-fuzz-separators.mcr",        // line 8: `GOTO :`
    "80-fuzz-keywords.mcr",          // line 26: bare `LABEL`
    "81-fuzz-unknowns.mcr",          // line 11: bare `DELAY`
    "82-fuzz-huge.mcr",              // line 4: 1MB FIND IMAGE decode
    "83-fuzz-roundtrip.mcr",         // line 22: `FIND PIXEL : FF0000` hex color
];

/// Fixtures that legitimately parse to ZERO commands — every line is
/// unknown to the parser, so `parse_commands` returns `Ok([])` rather
/// than an error. They cannot join the whole-corpus sweeps (which assert
/// a non-empty command list) and are covered by dedicated tests instead.
const EMPTY_OK_FIXTURES: &[&str] = &[
    // 74-* encoding probes that decode to text with NO recognizable
    // command lines (UTF-32 without BOM, or the `FF FE 00 00`
    // UTF-32-misdetected trap) — `parse_commands` returns `Ok([])`.
    // UTF-16 without BOM is sniffed and parses (data-loss rescue), so
    // `52-*`/`74-*-utf16*-nobom` are ordinary corpus members now.
    // Covered by `fuzz_fixtures.rs` decode tests.
    "74-fuzz-encoding-boms-utf16-nul-first.mcr",
    "74-fuzz-encoding-boms-utf32le-nobom.mcr",
];

/// `.mcr` paths relative to `FIXTURE_DIR` (`/`-separated), recursing into
/// subdirectories so a fixture dropped into a subdir still round-trips.
fn fixture_names() -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().is_some_and(|e| e == "mcr") {
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut names = Vec::new();
    walk(
        std::path::Path::new(FIXTURE_DIR),
        std::path::Path::new(FIXTURE_DIR),
        &mut names,
    );
    names.sort();
    names
}

fn parse_fixture(name: &str) -> Vec<SharedCommand> {
    // `File.OpenText` semantics (BOM sniff + UTF-16 decode) so the
    // `45-utf8-bom`/`46-utf16le-bom` fixtures parse like the specified loader.
    let text = mcr::read_text_csharp(&format!("{FIXTURE_DIR}/{name}")).unwrap();
    mcr::parse_commands(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Fixtures containing payloads whose UNESCAPED text contains a literal
/// `" : "` that `to_line` emits RAW (no ` :: ` re-escape), so
/// `serialize -> parse` is genuinely NOT idempotent for exactly those
/// commands — the emitted `" : "` re-splits the fields on the next parse.
/// Verified spec-faithful; these commands are excluded from the round-trip
/// signature comparison (by index — order and count are still asserted)
/// and the fixpoint is checked from the SECOND serialization onward,
/// where the cascade has settled.
///
/// Two raw-emission shapes exist:
/// * `SET CLIPBOARD` — `ToString` writes the text raw while the parser
///   applies the FULL unescape (`{#crlf#}` -> CRLF, then ` :: ` -> ` : `;
///   the specification reference vs the specification
///   `ToString`).
/// * `IF WINDOW EXISTS` — `IfWindowExistsCommand.ToString`
/// concatenates `Windowname` with NO
///   `.Replace(" : ", " :: ")`, unlike `IF WINDOW IN FOCUS`/`IF PROCESS
///   EXISTS` which do escape. The parser DOES unescape ` :: ` -> ` : `
///   (`mcr::unescape_title`), so a caption containing `" : "` re-splits.
///   (`IF CLIPBOARD EQUALS` is excluded: its `ToString` re-escapes
///   `" : "` -> `" :: "` like `escape_text`, so it stays idempotent —
///   the specification.)
const NON_IDEMPOTENT_FIXTURES: &[&str] = &[
    "04-text-clipboard.mcr",
    "14-escapes.mcr",
    "20-edge-fields.mcr",
    "60-nonidempotent-trailing-colon.mcr",
    // W4 fuzz fixtures whose `SET CLIPBOARD` payloads unescape ` :: ` to
    // a literal `" : "` that `to_line` then emits raw — same verified
    // C# non-idempotency as `14-escapes.mcr`.
    "73-fuzz-multiline-crlf.mcr",
    "79-fuzz-escapes.mcr",
];

/// Indices of commands whose stored payload contains `" : "` after
/// unescape AND whose `to_line` emits it raw enough to re-split on parse.
fn unstable_payload_indices(cmds: &[SharedCommand]) -> Vec<usize> {
    cmds.iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let c = c.lock().unwrap();
            let raw_emit = matches!(c.command_name(), "SET CLIPBOARD" | "IF WINDOW EXISTS");
            let has_colon_sep = c.describe().get(1).is_some_and(|t| t.contains(" : "));
            // `60-nonidempotent-trailing-colon.mcr`: `TYPE TEXT`'s
            // `to_line` DOES re-escape `" : "` -> `" :: "` via
            // `escape_text`, but a payload ending in `" :"` (e.g. text
            // `hi :` from `TYPE TEXT : hi : :` after the single trailing-
            // `" :"` strip) emits a line that itself ends in `" :"` — the
            // re-parse strips it again and loses the tail. `escape_text`
            // cannot repair this (no trailing space after the colon), so
            // test the emitted line directly.
            let trailing_colon_strip = c.to_line().ends_with(" :");
            ((raw_emit && has_colon_sep) || trailing_colon_strip).then_some(i)
        })
        .collect()
}

/// Every valid fixture: parse -> serialize (both variants) -> re-parse
/// yields the identical command signature, and each serializer output is
/// a fixpoint (`serialize(parse(serialize(x))) == serialize(x)`).
#[test]
fn every_fixture_round_trips_through_both_serializers() {
    openrecorder_engine::register_command_parsers();
    let mut checked = 0;
    for name in fixture_names() {
        if ABORT_FIXTURES.contains(&name.as_str()) || EMPTY_OK_FIXTURES.contains(&name.as_str()) {
            continue; // covered by the abort / empty-ok dedicated tests
        }
        let cmds = parse_fixture(&name);
        assert!(!cmds.is_empty(), "{name} produced no commands");
        let mut unstable = if NON_IDEMPOTENT_FIXTURES.contains(&name.as_str()) {
            unstable_payload_indices(&cmds)
        } else {
            Vec::new()
        };
        // w2 F3 + DELAY dormant-tail loss: `IF PROCESS EXISTS : <name> : 1`
        // loses its regex flag on save, and `DELAY : 5 : 0 : 999` loses
        // its randomize tail (both spec-faithful) — the extended signature
        // now sees them, so those indices join the unstable set and are
        // pinned below.
        let dormant_loss = dormant_loss_indices(&cmds);
        unstable.extend(dormant_loss.iter().copied());
        unstable.sort_unstable();
        unstable.dedup();

        for (variant, serialized) in [
            ("plain", serialize_commands(&cmds)),
            (
                "delay-prefix",
                serialize_commands_with_delay_prefixes(&cmds),
            ),
        ] {
            let reparsed = mcr::parse_commands(&serialized).unwrap_or_else(|e| {
                panic!("{name} ({variant}) re-parse failed: {e}\n{serialized}")
            });
            assert_eq!(
                cmds.len(),
                reparsed.len(),
                "{name} ({variant}) re-parse changed command count\n{serialized}"
            );
            if unstable.is_empty() {
                assert_eq!(
                    signature(&cmds),
                    signature(&reparsed),
                    "{name} ({variant}) round-trip changed commands\n{serialized}"
                );
                // Fixpoint: serializing the re-parsed list reproduces the same text.
                let reserialized = match variant {
                    "plain" => serialize_commands(&reparsed),
                    _ => serialize_commands_with_delay_prefixes(&reparsed),
                };
                assert_eq!(
                    serialized, reserialized,
                    "{name} ({variant}) serialization is not a fixpoint"
                );
            } else {
                // spec-faithful non-idempotent clipboard lines: every command
                // EXCEPT the flagged indices keeps its signature, and the
                // serialization reaches a fixpoint from the second pass on
                // (the mangled clipboard line re-parses to a stable form).
                let expected: Vec<_> = signature(&cmds)
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !unstable.contains(i))
                    .map(|(_, s)| s)
                    .collect();
                let actual: Vec<_> = signature(&reparsed)
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !unstable.contains(i))
                    .map(|(_, s)| s)
                    .collect();
                assert_eq!(
                    expected, actual,
                    "{name} ({variant}) round-trip changed stable commands\n{serialized}"
                );
                // Dormant-loss pin: every excluded dormant-loss index
                // round-trips to the same payload with ONLY the dormant
                // value cleared — anything else differing there would be
                // a new, unpinned loss.
                for &i in &dormant_loss {
                    let name = cmds[i].lock().unwrap().command_name();
                    match name {
                        "IF PROCESS EXISTS" => {
                            let (orig_name, orig_regex) = process_name_fields(&cmds[i]);
                            let (new_name, new_regex) = process_name_fields(&reparsed[i]);
                            assert!(
                                orig_regex,
                                "{name} ({variant}) dormant-loss index {i} had no regex flag set"
                            );
                            assert_eq!(
                                orig_name, new_name,
                                "{name} ({variant}) dormant-loss index {i} changed the process name"
                            );
                            assert!(
                                !new_regex,
                                "{name} ({variant}) dormant-loss index {i} kept its regex flag"
                            );
                        }
                        "DELAY" => {
                            let (orig_ms, orig_rand, orig_rand_ms) = delay_fields(&cmds[i]);
                            let (new_ms, new_rand, new_rand_ms) = delay_fields(&reparsed[i]);
                            assert!(
                                !orig_rand && orig_rand_ms != 0,
                                "{name} ({variant}) dormant-loss index {i} was not a dormant delay"
                            );
                            assert_eq!(
                                (orig_ms, orig_rand),
                                (new_ms, new_rand),
                                "{name} ({variant}) dormant-loss index {i} changed ms/randomize"
                            );
                            assert_eq!(
                                new_rand_ms, 0,
                                "{name} ({variant}) dormant-loss index {i} kept its randomize tail"
                            );
                        }
                        other => panic!(
                            "{name} ({variant}) dormant-loss index {i} is an unexpected command: {other}"
                        ),
                    }
                }
                let reserialized = match variant {
                    "plain" => serialize_commands(&reparsed),
                    _ => serialize_commands_with_delay_prefixes(&reparsed),
                };
                let reparsed2 = mcr::parse_commands(&reserialized).unwrap();
                let reserialized2 = match variant {
                    "plain" => serialize_commands(&reparsed2),
                    _ => serialize_commands_with_delay_prefixes(&reparsed2),
                };
                assert_eq!(
                    reserialized, reserialized2,
                    "{name} ({variant}) serialization never reaches a fixpoint"
                );
            }
        }
        checked += 1;
    }
    // Every `.mcr` except the abort-at-first-bad-line and zero-command
    // fixtures is a valid corpus member — derive the count so new
    // fixtures don't need a test edit.
    let total = fixture_names().len();
    assert_eq!(
        checked,
        total - ABORT_FIXTURES.len() - EMPTY_OK_FIXTURES.len(),
        "valid-fixture count drifted"
    );
}

/// `16-malformed-edge.mcr` aborts the whole-file parse at the first bad
/// line (bare `DELAY`, line 12) — `ReadCommandsFromFile` throws rather
/// than skipping, unlike unknown commands which yield nothing.
#[test]
fn malformed_edge_fixture_aborts_at_line_12() {
    openrecorder_engine::register_command_parsers();
    let text = std::fs::read_to_string(format!("{FIXTURE_DIR}/16-malformed-edge.mcr")).unwrap();
    match mcr::parse_commands(&text) {
        Err(ParseError {
            line, line_text, ..
        }) => {
            assert_eq!(line, 12);
            assert_eq!(line_text, "DELAY");
        }
        Ok(cmds) => panic!("expected ParseError, got {} commands", cmds.len()),
    }
}

/// `59-parse-error-edges.mcr` aborts the whole-file parse at line 1 —
/// `WAIT FOR USER : 88` is missing `array[2]` (modifier flags), which is
/// indexed outside any try/catch in the specified factory.
#[test]
fn parse_error_edges_fixture_aborts_at_line_1() {
    openrecorder_engine::register_command_parsers();
    let text = std::fs::read_to_string(format!("{FIXTURE_DIR}/59-parse-error-edges.mcr")).unwrap();
    match mcr::parse_commands(&text) {
        Err(ParseError {
            line, line_text, ..
        }) => {
            assert_eq!(line, 1);
            assert_eq!(line_text, "WAIT FOR USER : 88");
        }
        Ok(cmds) => panic!("expected ParseError, got {} commands", cmds.len()),
    }
}

/// `52-utf16le-no-bom.mcr` is UTF-16LE WITHOUT a BOM: `File.OpenText`
/// does not sniff it and would open an empty macro; the data-loss
/// rescue sniffs the NUL pattern, so all three commands parse.
#[test]
fn utf16le_no_bom_fixture_parses_via_sniff() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("52-utf16le-no-bom.mcr");
    assert_eq!(cmds.len(), 3, "expected 3 commands, got {}", cmds.len());
}

/// Documented intentional normalizations — cases where the serialized
/// text deliberately differs from the source while staying parse-equivalent
/// (see `MANIFEST.md` and `mcr_write` module docs).
#[test]
fn documented_serialization_normalizations() {
    openrecorder_engine::register_command_parsers();

    // `01-delays.mcr`: `"<int> : "` prefixes and `"500 : DELAY"` are source
    // sugar. Plain serialization emits canonical `DELAY : <ms>` lines; the
    // delay-prefix variant folds a delay into the next command's prefix.
    // `0 : DELAY` / `-5 : DELAY` produced no commands at all, and the
    // `100 : NOT A REAL COMMAND` quirk yields a lone `DelayCommand(100)`.
    // Line 5 `100 : Mouse : ...` yields `DelayCommand(100)` + `Mouse`.
    let cmds = parse_fixture("01-delays.mcr");
    assert_eq!(cmds.len(), 12);
    let plain = serialize_commands(&cmds);
    assert!(plain.contains("DELAY : 500\n"), "{plain}");
    assert!(plain.contains("DELAY : 250 : 1 : 100\n"), "{plain}");
    // No folded prefixes survive in the plain form.
    assert!(!plain.lines().any(|l| l.starts_with("100 : ")), "{plain}");
    let prefixed = serialize_commands_with_delay_prefixes(&cmds);
    assert!(
        prefixed.contains("250 : Keyboard : Enter : KeyPress\n"),
        "{prefixed}"
    );
    assert!(prefixed.contains("500 : DELAY : 0\n"), "{prefixed}");

    // `10-labels-goto.mcr`: `LABEL`/`COMMENT` are StartsWith+Substring
    // prefix matches — the boundary characters are eaten — while
    // `GOTO :no_space...` lacks the `" : "` separator and parses to nothing.
    // `LABEL :no_space...` (space before the colon) -> Substring(8) lands
    // on 'o' -> label `o_space_after_keyword`; `COMMENT:no_space...` ->
    // Substring(10) lands on '_' -> comment text `_space_after_keyword`.
    // `GOTO :no_space...` has no `" : "` separator and parses to nothing.
    let cmds = parse_fixture("10-labels-goto.mcr");
    let labels: Vec<String> = cmds
        .iter()
        .filter_map(|c| {
            let c = c.lock().unwrap();
            c.label_name().map(str::to_string)
        })
        .collect();
    assert_eq!(
        labels,
        vec![
            "start".to_string(),
            "loop_begin".to_string(),
            "done".to_string(),
            "o_space_after_keyword".to_string()
        ]
    );
    let comments: Vec<String> = cmds
        .iter()
        .filter(|c| c.lock().unwrap().command_name() == "COMMENT")
        .map(|c| c.lock().unwrap().describe()[1].clone())
        .collect();
    assert!(
        comments.contains(&"_space_after_keyword".to_string()),
        "{comments:?}"
    );
    // Only the three well-formed GOTO lines survived.
    let gotos: Vec<String> = cmds
        .iter()
        .filter(|c| c.lock().unwrap().command_name() == "GOTO")
        .map(|c| c.lock().unwrap().describe()[1].clone())
        .collect();
    assert_eq!(
        gotos,
        vec![
            "start".to_string(),
            "done".to_string(),
            "loop_begin".to_string()
        ]
    );

    // `15-compiled-exe-trailer.mcr`: the `abortkey=…` trailer parses to
    // null and is never re-emitted by the command serializer.
    let cmds = parse_fixture("15-compiled-exe-trailer.mcr");
    assert_eq!(cmds.len(), 4);
    let plain = serialize_commands(&cmds);
    assert_eq!(plain.lines().count(), 4);
    assert!(!plain.contains("abortkey"), "{plain}");

    // `14-escapes.mcr`: `SET CLIPBOARD`'s `to_line` writes the payload RAW
    // (no ` :: ` escaping — the asymmetric quirk), so its serialized line
    // keeps literal `" : "` sequences inside the text fields. Because the
    // parser now applies the FULL C# unescape (` :: ` -> ` : `), the stored
    // text really does contain `" : "` and the emitted line re-splits on
    // re-parse — a verified C# non-idempotency (see
    // `NON_IDEMPOTENT_FIXTURES` above).
    let plain = serialize_commands(&parse_fixture("14-escapes.mcr"));
    assert!(
        plain.contains("SET CLIPBOARD :  : leading and trailing  :  : 0 : p\n"),
        "{plain}"
    );

    // `17-kitchen-sink.mcr` / `18-recorded-sample.mcr` / `19-verify-test.mcr`:
    // representative multi-type macros — covered by the generic round-trip
    // test; here we pin command counts so a parser regression that silently
    // drops a line is caught. `20-edge-fields.mcr` yields 25 commands:
    // 24 lines, with ` 250 : DELAY : 10` producing TWO DelayCommands.
    assert_eq!(parse_fixture("17-kitchen-sink.mcr").len(), 52);
    assert_eq!(parse_fixture("18-recorded-sample.mcr").len(), 3);
    assert_eq!(parse_fixture("19-verify-test.mcr").len(), 3);
    assert_eq!(parse_fixture("20-edge-fields.mcr").len(), 25);
}

/// The in-crate `tests/fixtures/mcr/playmacro_*.mcr` pair: parent inlines
/// the child via `PLAY MACRO` at collection level (parser fixture only —
/// playback-level inlining is covered in `playback_semantics.rs`).
#[test]
fn playmacro_fixture_pair_parses() {
    openrecorder_engine::register_command_parsers();
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mcr");
    for name in ["playmacro_child.mcr", "playmacro_parent.mcr"] {
        let text = std::fs::read_to_string(format!("{dir}/{name}")).unwrap();
        let cmds = mcr::parse_commands(&text).unwrap();
        assert!(!cmds.is_empty(), "{name}");
        // Round-trip holds for these too.
        let serialized = serialize_commands(&cmds);
        let reparsed = mcr::parse_commands(&serialized).unwrap();
        assert_eq!(signature(&cmds), signature(&reparsed), "{name}");
    }
}

/// Per-fixture command-count pins for the WHOLE corpus — a parser
/// regression that silently drops or invents a command is caught even
/// when the round-trip signature happens to stay self-consistent.
/// Counts were generated by running `mcr::parse_commands` over every
/// fixture; the two abort-at-first-bad-line fixtures
/// (`16-malformed-edge.mcr`, `21-edge-errors.mcr`) are asserted to FAIL
/// parsing rather than counted.
#[test]
fn every_fixture_command_count_is_pinned() {
    openrecorder_engine::register_command_parsers();
    const EXPECTED: &[(&str, usize)] = &[
        ("01-delays.mcr", 12),
        ("02-mouse.mcr", 19),
        ("03-keyboard.mcr", 33),
        ("04-text-clipboard.mcr", 22),
        ("05-messages.mcr", 5),
        ("06-files-urls.mcr", 18),
        ("07-windows-processes.mcr", 19),
        ("08-wait-for-user.mcr", 6),
        ("09-control-flow.mcr", 33),
        ("10-labels-goto.mcr", 15),
        ("11-pixel-screen.mcr", 8),
        ("12-image-screen.mcr", 5),
        ("13-run-csharp.mcr", 3),
        ("14-escapes.mcr", 12),
        ("15-compiled-exe-trailer.mcr", 4),
        ("17-kitchen-sink.mcr", 52),
        ("18-recorded-sample.mcr", 3),
        ("19-verify-test.mcr", 3),
        ("20-edge-fields.mcr", 25),
        ("22-wait-window-process.mcr", 15),
        ("22-wait-window-timeouts.mcr", 16),
        ("22-wait-window-titles.mcr", 10),
        ("22-wait-window-user-cursor.mcr", 15),
        ("23-wait-for-cursor-edge.mcr", 7),
        ("23-wait-for-user-anything.mcr", 9),
        ("23-wait-for-user-hotkey.mcr", 17),
        ("23-wait-for-window-process-edge.mcr", 11),
        ("24-if-pixel-color-equals.mcr", 14),
        ("24-if-pixel-find-pixel.mcr", 8),
        ("24-if-pixel-found.mcr", 8),
        ("25-if-image-basics.mcr", 11),
        ("25-if-image-field-edges.mcr", 10),
        ("25-if-image-payload-quirks.mcr", 7),
        ("26-flow-nest-goto-label.mcr", 21),
        ("26-flow-nest-if-else.mcr", 31),
        ("26-flow-nest-random-repeat.mcr", 27),
        ("26-flow-nest-repeat-depth.mcr", 31),
        ("27-type-formats-date-custom.mcr", 45),
        ("27-type-formats-date-literals-edge.mcr", 21),
        ("27-type-formats-date-standard.mcr", 24),
        ("27-type-formats-environment.mcr", 18),
        ("28-keyboard-chords.mcr", 21),
        ("28-keyboard-events.mcr", 15),
        ("28-keyboard-keycode.mcr", 15),
        ("28-keyboard-keys.mcr", 39),
        ("29-mouse-coords.mcr", 22),
        ("29-mouse-events.mcr", 37),
        ("29-mouse-recorded.mcr", 11),
        ("29-mouse-wheel.mcr", 17),
        ("30-file-cmds-delete-copy.mcr", 9),
        ("30-file-cmds-if-exists.mcr", 11),
        ("30-file-cmds-open-file.mcr", 9),
        ("30-file-cmds-run-csharp.mcr", 6),
        ("31-process-cmds-edge.mcr", 9),
        ("31-process-cmds-wait-exists.mcr", 13),
        ("32-window-cmds-if.mcr", 13),
        ("32-window-cmds-move.mcr", 6),
        ("32-window-cmds-switch-close.mcr", 12),
        ("32-window-cmds-workflow.mcr", 15),
        ("33-playmacro-basic.mcr", 14),
        ("33-playmacro-child.mcr", 9),
        ("33-playmacro-edge.mcr", 10),
        ("33-playmacro-parent.mcr", 8),
        ("34-delay-prefix-commands.mcr", 93),
        ("34-delay-prefix-quirks.mcr", 7),
        ("34-delay-prefix-values.mcr", 13),
        ("34-delay-prefix-whitespace.mcr", 9),
        ("35-escapes-clipboard-csharp.mcr", 8),
        ("35-escapes-raw-fields.mcr", 9),
        ("35-escapes-text-payloads.mcr", 14),
        ("35-escapes-window-titles.mcr", 9),
        ("36-field-edge-empty-middle.mcr", 10),
        ("36-field-edge-numeric.mcr", 18),
        ("36-field-edge-trailing.mcr", 13),
        ("36-field-edge-values.mcr", 25),
        ("37-realworld-daily-report.mcr", 61),
        ("37-realworld-file-backup.mcr", 30),
        ("37-realworld-game-macro.mcr", 30),
        ("37-realworld-login-form.mcr", 29),
        ("37-realworld-notepad-note.mcr", 33),
        ("38-case-keywords.mcr", 2),
        ("39-label-comment-collisions.mcr", 6),
        ("40-bare-keyword-suffixes.mcr", 10),
        ("41-repeat-minimal.mcr", 17),
        ("42-empty-middle-payloads.mcr", 17),
        ("43-wait-for-user-flags.mcr", 5),
        ("44-vpn-shutdown-cmds.mcr", 6),
        ("45-utf8-bom.mcr", 2),
        ("46-utf16le-bom.mcr", 3),
        ("47-lone-cr.mcr", 3),
        ("48-prefix-sign-edge.mcr", 3),
        ("49-utf16be-bom.mcr", 3),
        ("50-utf32le-bom.mcr", 3),
        ("51-utf32be-bom.mcr", 3),
        ("52-utf16le-no-bom.mcr", 3), // sniffed UTF-16 rescue
        ("53-invalid-utf8.mcr", 3),
        ("55-label-goto-colon-space.mcr", 7),
        ("56-trailing-colon-quirks.mcr", 5),
        ("57-raw-fields-more.mcr", 8),
        ("58-alt-keywords-null.mcr", 3),
        ("60-nonidempotent-trailing-colon.mcr", 2),
        ("61-wait-for-partial-tail.mcr", 8),
        // W4 fuzz fixtures that parse cleanly (proposals 73/74/79).
        ("73-fuzz-multiline-crlf.mcr", 23),
        ("74-fuzz-encoding-boms.mcr", 2),
        ("74-fuzz-encoding-boms-lone-surrogate.mcr", 1),
        ("74-fuzz-encoding-boms-ufeff-mid.mcr", 1),
        ("74-fuzz-encoding-boms-utf16-odd-tail.mcr", 2),
        ("74-fuzz-encoding-boms-utf16be.mcr", 2),
        ("74-fuzz-encoding-boms-utf16le.mcr", 2),
        ("74-fuzz-encoding-boms-utf16be-nobom.mcr", 2), // sniffed rescue
        ("74-fuzz-encoding-boms-utf16le-nobom.mcr", 2), // sniffed rescue
        ("74-fuzz-encoding-boms-utf32be.mcr", 2),
        ("74-fuzz-encoding-boms-utf32le.mcr", 2),
        ("79-fuzz-escapes.mcr", 33),
        // T7 dedicated WAIT FOR window fixtures (audit w4-test-gap-round2).
        ("84-wait-for-window-match.mcr", 13),
        ("85-wait-for-window-modes.mcr", 11),
        // W10 flag/extreme-value fixtures (audit/w10-fixtures-gap.md).
        ("86-non1-flag-values.mcr", 25),
        ("87-clipboard-compare-type-oob.mcr", 9),
        ("88-repeat-extremes-valid.mcr", 24),
        ("89-increment-delay-waituser-extremes.mcr", 21),
        ("90-image-similarity-region-edges.mcr", 12),
        ("91-run-csharp-degenerate.mcr", 8),
        ("92-open-file-args-split.mcr", 9),
        ("93-if-window-flag-discriminants.mcr", 13),
    ];
    for (name, expected) in EXPECTED {
        let actual = parse_fixture(name).len();
        assert_eq!(actual, *expected, "{name} command count drifted");
    }
    // The table must cover every parseable fixture — derive the fixture
    // list so a newly added .mcr fails here until pinned.
    let pinned: std::collections::HashSet<&str> = EXPECTED.iter().map(|(n, _)| *n).collect();
    for name in fixture_names() {
        if ABORT_FIXTURES.contains(&name.as_str()) || EMPTY_OK_FIXTURES.contains(&name.as_str()) {
            continue; // abort/empty fixtures, covered by dedicated tests
        }
        assert!(
            pinned.contains(name.as_str()),
            "{name} missing from the command-count table"
        );
    }
    assert_eq!(pinned.len(), EXPECTED.len(), "duplicate table entry");
}
