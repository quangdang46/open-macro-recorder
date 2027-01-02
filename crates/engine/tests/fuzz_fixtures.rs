//! Integration tests: the W4 adversarial fuzz fixtures
//! (`tests/fixtures/mcr/70-fuzz-*` .. `83-fuzz-*`, materialized from
//! `audit/fixtures-proposals/`, proposals 70-83).
//!
//! These fixtures are NOT valid whole-file corpus members — nearly all
//! abort `parse_commands` at their first bad line (they are listed in
//! `corpus_roundtrip.rs::ABORT_FIXTURES` / `EMPTY_OK_FIXTURES` and skipped
//! by the directory sweeps in `mcr_parse.rs`). This file pins the PORT's
//! actual per-line / per-entry-point behavior so regressions are caught;
//! expectations that depend on .NET runtime semantics (linguistic string
//! comparison, `Enum.Parse`, GDI+ decode leniency, `StreamReader`
//! encoding detection, native-digit `int.Parse`) are marked `VERIFY:` —
//! they assert what this implementation does TODAY, not confirmed reference behavior.
//!
//! Entry points (per the proposal README):
//! * **file** — `read_text_csharp` + `parse_commands` (untrimmed lines,
//!   `"<int> : "` delay prefix, `" : "` separator).
//! * **multiline** — `parse_multiline` (`Split('\\n')`, no delay prefix).
//! * **paste** — `parse_command_string_auto(line.trim())`.

use openrecorder_engine::command::SharedCommand;
use openrecorder_engine::mcr::{self, ParseError};

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/mcr");

fn fixture_text(name: &str) -> String {
    // `File.OpenText` semantics (BOM sniff + lossy decode).
    mcr::read_text_csharp(&format!("{FIXTURE_DIR}/{name}")).unwrap()
}

fn lines(name: &str) -> Vec<String> {
    // Physical lines exactly as `ReadCommandsFromFile` sees them.
    mcr::csharp_lines(&fixture_text(name))
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn to_lines(cmds: &[SharedCommand]) -> Vec<String> {
    cmds.iter().map(|c| c.lock().unwrap().to_line()).collect()
}

/// One line's outcome under the FILE entry point.
#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    /// Line is whitespace-only -> skipped before parsing.
    Blank,
    /// Parses to zero commands (unknown line -> C# null / Rust skip).
    Skip,
    /// `ParseError` — aborts the whole-file parse in C#.
    Err,
    /// Parses to commands; the `&'static` strings are expected `to_line()`s.
    Ok(&'static [&'static str]),
}

/// Assert the per-line outcome table for `name` (FILE entry). `Ok`
/// variants compare `to_line()` exactly; `OkName` is not needed — keep
/// payloads short.
fn assert_line_outcomes(name: &str, expected: &[Outcome]) {
    openrecorder_engine::register_command_parsers();
    let lines = lines(name);
    assert_eq!(
        lines.len(),
        expected.len(),
        "{name}: physical line count drifted"
    );
    for (i, (line, want)) in lines.iter().zip(expected.iter()).enumerate() {
        if line.trim().is_empty() {
            assert_eq!(*want, Outcome::Blank, "{name}:{} {line:?}", i + 1);
            continue;
        }
        match mcr::parse_commands(line) {
            Ok(cmds) => {
                let got = to_lines(&cmds);
                match want {
                    Outcome::Skip => assert!(
                        got.is_empty(),
                        "{name}:{} {line:?} expected skip, got {got:?}",
                        i + 1
                    ),
                    Outcome::Ok(want_lines) => assert_eq!(
                        got,
                        want_lines.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                        "{name}:{} {line:?}",
                        i + 1
                    ),
                    other => panic!("{name}:{} {line:?} expected {other:?}, got {got:?}", i + 1),
                }
            }
            Err(e) => {
                assert_eq!(
                    *want,
                    Outcome::Err,
                    "{name}:{} {line:?} unexpected {e}",
                    i + 1
                )
            }
        }
    }
}

/// Assert the whole-file parse aborts at `line` (1-based).
fn assert_file_aborts_at(name: &str, line: usize) {
    openrecorder_engine::register_command_parsers();
    match mcr::parse_commands(&fixture_text(name)) {
        Err(ParseError {
            line: got,
            line_text,
            ..
        }) => {
            assert_eq!(got, line, "{name} abort line drifted");
            assert!(!line_text.is_empty(), "{name} abort line_text empty");
        }
        Ok(cmds) => panic!("{name}: expected ParseError, got {} commands", cmds.len()),
    }
}

// ---------------------------------------------------------------------------
// Whole-file abort fixtures — first bad line kills the parse (C# throw).
// ---------------------------------------------------------------------------

/// All eleven `.mcr` fuzz fixtures that abort `parse_commands` pin their
/// first-error line here (the sweep-level detail lives in the per-line
/// tests below).
#[test]
fn fuzz_abort_fixtures_fail_at_pinned_first_line() {
    for (name, line) in [
        ("70-fuzz-culture-ignorable.mcr", 8),
        ("71-fuzz-enumparse-events.mcr", 2),
        ("72-fuzz-image-payloads.mcr", 1),
        ("75-fuzz-int-forms.mcr", 9),
        ("76-fuzz-field-counts.mcr", 1),
        ("77-fuzz-coord-prefixes.mcr", 1),
        ("78-fuzz-separators.mcr", 8),
        ("80-fuzz-keywords.mcr", 27), // bare LABEL loads; LABELX aborts
        ("81-fuzz-unknowns.mcr", 11),
        ("82-fuzz-huge.mcr", 4),
        ("83-fuzz-roundtrip.mcr", 34),
    ] {
        assert_file_aborts_at(name, line);
    }
}

// ---------------------------------------------------------------------------
// 70 — culture-ignorable characters in keyword/separator positions.
// ---------------------------------------------------------------------------

/// RESOLVED (W4-M11): .NET `StartsWith`/`IndexOf`/`EndsWith` use
/// CurrentCulture linguistic comparison — collation-ignorable chars
/// (U+00AD soft hyphen, U+2060 word joiner, verified empirically against
/// .NET 8/ICU en-US) are SKIPPED on both sides, while NBSP U+00A0 has a
/// real weight and does NOT match. This implementation now replicates this via
/// `primitives::culture_*` (`LA\u{AD}BEL` parses as `LABEL`,
/// `Key\u{AD}Code5` hits the `KeyCode` escape then fails
/// `int.Parse("e5")` -> line 8 aborts the file, matching C#).
#[test]
fn fuzz70_culture_ignorable_per_line() {
    assert_line_outcomes(
        "70-fuzz-culture-ignorable.mcr",
        &[
            // LA\u{ad}BEL : x — soft hyphen ignored -> StartsWith("LABEL")
            // hits; Substring(8) drops L,A,\u{ad},B,E,L,' ',':' -> " x".
            Outcome::Ok(&["LABEL :  x"]),
            // LABEL\u{2060} : x — WORD JOINER after the prefix; same
            // Substring(8) -> " x".
            Outcome::Ok(&["LABEL :  x"]),
            Outcome::Skip, // MOU\u{ad}SE — field keywords are ordinal `switch`
            Outcome::Skip, // 5\u{ad} : DELAY — soft hyphen inside int prefix
            Outcome::Skip, // ENDIF\u{a0}: — NBSP is NOT ignorable/whitespace-eq
            // "Click\u{a0}:" has no trailing " : " strip; event name
            // "Click\u{a0}:" is unknown -> default LeftButtonDown.
            Outcome::Ok(&["Mouse : 1 : 2 : LeftButtonDown : 0 : 0 : 0"]),
            // DELAY\u{a0}:\u{a0}5 — NBSP is not " : ", but the
            // hand-authored separator spelling loads it.
            Outcome::Ok(&["DELAY : 5"]),
            // Key\u{ad}Code5 — IndexOf("KeyCode") ignores the soft hyphen
            // -> Substring(7) = "e5" -> int.Parse fails -> ABORT (line 8).
            Outcome::Err,
            // \u{ad}R10 coord: StartsWith("R") ignores the soft hyphen ->
            // Substring(1) = "R10" -> int.Parse fails -> ABORT (unreached
            // per-line; the file dies at line 8 first, like C#).
            Outcome::Err,
        ],
    );
}

// ---------------------------------------------------------------------------
// 71 — Mouse event-name Enum.Parse battery (proposal 71, [VERIFY] per name).
// ---------------------------------------------------------------------------

/// Every event name is emitted twice: with a `: 0` tail and bare. The bare
/// `Wheel` forms expose the Wheel-only `array[4]` read (missing tail ->
/// ParseError); all other bare events default the missing tail fields.
/// VERIFY: `Enum.Parse` on .NET accepts whitespace/case variants and
/// numeric forms differently than `MouseEventCodes::from_event_name`.
#[test]
fn fuzz71_enumparse_events_per_line() {
    const WHEEL: &[&str] = &["Mouse : 1 : 2 : Wheel : 0 : 0 : 0"];
    const CLICK: &[&str] = &["Mouse : 1 : 2 : Click : 0 : 0 : 0"];
    const LEFT: &[&str] = &["Mouse : 1 : 2 : LeftButtonDown : 0 : 0 : 0"];
    const RIGHT: &[&str] = &["Mouse : 1 : 2 : RightClick : 0 : 0 : 0"];
    assert_line_outcomes(
        "71-fuzz-enumparse-events.mcr",
        &[
            Outcome::Ok(WHEEL), // "Wheel  " trailing spaces trimmed
            Outcome::Err,       // "Wheel " bare -> array[4] OOR
            Outcome::Ok(WHEEL), // " Wheel " padded
            Outcome::Err,       // " Wheel" bare
            Outcome::Ok(WHEEL), // 522 == Wheel discriminant
            Outcome::Err,
            Outcome::Ok(WHEEL), // " 522"
            Outcome::Err,
            Outcome::Ok(WHEEL), // "+522"
            Outcome::Err,
            Outcome::Ok(WHEEL), // "0522"
            Outcome::Err,
            // Case variants of member names load as that event (like
            // the keyboard event parser); the bare Wheel forms still
            // abort on the missing array[4] tail.
            Outcome::Ok(WHEEL), // "wheel"
            Outcome::Err,
            Outcome::Ok(WHEEL), // "WHEEL"
            Outcome::Err,
            // Comma lists: port keeps the FIRST resolvable event for
            // "Click, Move" but "Move, Wheel" resolves Wheel — VERIFY
            // against `GetMouseCodeByEventName`'s split/OR logic.
            Outcome::Ok(CLICK),
            Outcome::Ok(CLICK),
            Outcome::Ok(CLICK),
            Outcome::Ok(CLICK),
            Outcome::Ok(WHEEL),
            Outcome::Err, // "Move, Wheel" bare -> Wheel needs array[4]
            // Bogus/empty members poison the whole name -> LeftButtonDown.
            Outcome::Ok(LEFT),
            Outcome::Ok(LEFT),
            Outcome::Ok(LEFT),
            Outcome::Ok(LEFT),
            // "0x204"/"5.0" are not decimal -> unknown -> LeftButtonDown.
            // VERIFY: .NET Enum.Parse does NOT accept 0x/float forms either.
            Outcome::Ok(LEFT),
            Outcome::Ok(LEFT),
            Outcome::Ok(LEFT),
            Outcome::Ok(LEFT),
            Outcome::Err, // u64 overflow -> Enum.Parse OverflowException
            Outcome::Err,
            Outcome::Ok(CLICK), // -1 -> Click discriminant
            Outcome::Ok(CLICK),
            Outcome::Ok(RIGHT), // -2 -> RightClick discriminant
            Outcome::Ok(RIGHT),
            Outcome::Ok(CLICK), // "Click\t" tab trimmed
            Outcome::Ok(CLICK),
        ],
    );
}

// ---------------------------------------------------------------------------
// 72 — image payload battery (proposal 72, [VERIFY] GDI+ vs `image` crate).
// ---------------------------------------------------------------------------

/// FIND IMAGE / IF IMAGE payloads: real PNG/BMP/GIF/JPEG/TIFF decode
/// and re-encode to a canonical BMP base64 payload; the synthetic EMF
/// and WMF minimal headers FAIL decode in the `image` crate (VERIFY:
/// whether GDI+ accepts them is itself part of the probe — a divergence
/// candidate). Truncated/corrupt/invalid-base64/whitespace-only
/// payloads abort; `"FIND IMAGE :  : 0"` (empty payload) parses to an
/// empty-payload command while the whitespace-only `"   "` payload
/// fails decode. VERIFY all decode leniency against the real binary.
/// ICO payloads parse since the ENG-4 remainder fix (AC27): this implementation
/// parses the ICO container itself because the `image` crate rejects
/// non-RGBA PNG entries inside ICOs.
#[test]
fn fuzz72_image_payloads_per_line() {
    openrecorder_engine::register_command_parsers();
    let lines = lines("72-fuzz-image-payloads.mcr");
    assert_eq!(lines.len(), 17);
    let mut ok = 0;
    let mut err = 0;
    for (i, line) in lines.iter().enumerate() {
        match mcr::parse_commands(line) {
            Ok(cmds) => {
                ok += 1;
                assert_eq!(cmds.len(), 1, "72:{} {line:?}", i + 1);
                let name = cmds[0].lock().unwrap().command_name().to_string();
                assert!(
                    matches!(name.as_str(), "FIND IMAGE" | "IF IMAGE"),
                    "72:{} unexpected {name}",
                    i + 1
                );
            }
            Err(_) => err += 1,
        }
    }
    // Lines 2-5 (BMP/GIF/JPEG/TIFF), 8 (ICO), 14 (empty payload) and
    // 15 (IF IMAGE PNG) parse — 7 commands; the other 10 abort,
    // including the synthetic EMF/WMF headers (line 7 and the IF IMAGE
    // EMF at 16).
    // NOTE: line 14 `FIND IMAGE :  : 0` has an EMPTY base64 field and
    // still produces a command — VERIFY against `Convert.FromBase64String("")`
    // + `Image.FromStream` on an empty stream.
    assert_eq!((ok, err), (7, 10), "72 parse/abort counts drifted");
    // Spot-check: line 15 IF IMAGE (PNG payload) keeps its flag/region
    // fields and re-encodes as canonical BMP base64. (Line 16 is the
    // EMF-payload IF IMAGE which aborts like its FIND IMAGE sibling.)
    let cmds = mcr::parse_commands(&lines[14]).unwrap();
    let tl = cmds[0].lock().unwrap().to_line();
    assert!(tl.starts_with("IF IMAGE : Qk06"), "{tl}");
    assert!(tl.ends_with(" : 0 : 90 : 0 : 0;0;1;1"), "{tl}");
    // Line 17's raw \x0b inside the payload is NOT ignored (only
    // space/tab/CR/LF are) -> invalid base64 -> abort.
    assert!(mcr::parse_commands(&lines[16]).is_err());
}

// ---------------------------------------------------------------------------
// 73 — multiline CRLF entry (file-vs-multiline divergence, proposal 73).
// ---------------------------------------------------------------------------

/// RESOLVED (W4-M11): the REFERENCE `ReadCommandsFromMultilineString`
/// does NOT trim — it passes each raw `Split('\n')` segment (trailing
/// `\r` included) to `CreateFromCommandString`. An earlier `TrimEnd('\r')`
/// approximation has been reverted to match the reference behaviour. Consequences, all pinned here:
/// field commands keep `\r` inside payloads (`GOTO : lbl\r` -> label
/// `lbl\r`, `SET CLIPBOARD`/`TYPE TEXT`/`RUN CSHARP` texts retain
/// `\r`); `int.Parse` fields still parse (`5\r` trims as whitespace).
/// The nine bare keywords keep their `\r` too, but the keyword match
/// treats it as padding, so they parse instead of being silently
/// dropped from a CRLF paste (23 of 23 lines produce commands);
/// `WAIT FOR : t : appear\r` likewise reads the mode as `appear`.
#[test]
fn fuzz73_multiline_crlf_file_and_multiline_diverge() {
    openrecorder_engine::register_command_parsers();
    let text = fixture_text("73-fuzz-multiline-crlf.mcr");
    let file_cmds = mcr::parse_commands(&text).unwrap();
    let multi_cmds = mcr::parse_multiline(&text).unwrap();
    assert_eq!(file_cmds.len(), 23);
    // All 23 lines parse on the multiline entry too: the 9
    // bare-keyword lines' `\r` is keyword padding, and the 14
    // field-command lines parse with `\r` in payloads.
    assert_eq!(multi_cmds.len(), 23);
    let file_lines = to_lines(&file_cmds);
    let multi_lines = to_lines(&multi_cmds);
    // Every bare-keyword command survives on the multiline entry.
    for bare in [
        "BREAKPOINT",
        "ENDIF",
        "ELSE",
        "ENDREPEAT",
        "EXIT LOOP",
        "PAUSE PLAYBACK",
        "PASTE",
        "CLEAR CLIPBOARD",
        "WAIT FOR CURSOR",
    ] {
        assert!(
            multi_lines.iter().any(|l| l == bare),
            "multiline dropped bare {bare}: {multi_lines:?}"
        );
    }
    // `DELAY : -3\r` still parses (int.Parse trims `\r`).
    assert!(
        multi_lines.contains(&"DELAY : -3".to_string()),
        "{multi_lines:?}"
    );
    // `appear\r` reads as the appear mode (padding-trimmed); the
    // missing `array[3]` tail leaves the try{} defaults (ms=0, regex=0).
    assert!(
        multi_lines.contains(&"WAIT FOR : t : appear : 0 : 0".to_string()),
        "{multi_lines:?}"
    );
    // Payloads retain the trailing `\r` verbatim.
    assert!(
        multi_lines.iter().any(|l| l == "GOTO : lbl\r"),
        "{multi_lines:?}"
    );
    assert!(
        multi_lines.iter().any(|l| l.contains('\r')),
        "expected \r-bearing payloads: {multi_lines:?}"
    );
    // File entry is unaffected (ReadLine consumes \r\n).
    assert!(
        file_lines.iter().all(|l| !l.contains('\r')),
        "{file_lines:?}"
    );
}

// ---------------------------------------------------------------------------
// 74 — encoding / BOM battery (proposal 74, [VERIFY] StreamReader sniff).
// ---------------------------------------------------------------------------

/// Decode-level pins for every `74-fuzz-encoding-boms*` file. VERIFY:
/// `decode_stream_reader`'s UTF-32-first sniff order and
/// lone-surrogate U+FFFD production are compared against
/// `File.OpenText`/`StreamReader` semantics — the U+FFFD counts
/// below are the PORT's actual output, not reference-confirmed.
/// Mid-file line-start U+FEFF stripping and odd-tail byte dropping
/// are deliberate data-loss rescues diverging from `StreamReader`.
#[test]
fn fuzz74_encoding_boms_decode_matrix() {
    // (name, expected decoded text, expected U+FFFD count, expected commands)
    let cases: &[(&str, &str, usize, &[&str])] = &[
        (
            "74-fuzz-encoding-boms.mcr",
            "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
            0,
            &["DELAY", "MOUSE"],
        ),
        (
            "74-fuzz-encoding-boms-utf16le.mcr",
            "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
            0,
            &["DELAY", "MOUSE"],
        ),
        (
            "74-fuzz-encoding-boms-utf16be.mcr",
            "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
            0,
            &["DELAY", "MOUSE"],
        ),
        (
            "74-fuzz-encoding-boms-utf32le.mcr",
            "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
            0,
            &["DELAY", "MOUSE"],
        ),
        (
            "74-fuzz-encoding-boms-utf32be.mcr",
            "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
            0,
            &["DELAY", "MOUSE"],
        ),
        // Lone surrogates at both ends -> U+FFFD; the FFFD-prefixed
        // `DELAY` line and trailing FFFD line are unknown -> only MOUSE.
        // VERIFY: .NET UTF-16 decoder replacement behaviour for lone
        // surrogates (count AND position of U+FFFD).
        (
            "74-fuzz-encoding-boms-lone-surrogate.mcr",
            "\u{FFFD}DELAY : 5\r\nMouse : 1 : 2 : Click\r\n\u{FFFD}",
            2,
            &["MOUSE"],
        ),
        // Mid-file UTF-8 BOM at a line start is stripped at decode
        // (data-loss rescue, like repeated leading BOMs) -> both
        // DELAY lines parse instead of the second being unknown.
        (
            "74-fuzz-encoding-boms-ufeff-mid.mcr",
            "DELAY : 5\nDELAY : 6\n",
            0,
            &["DELAY", "DELAY"],
        ),
        // Odd UTF-16 tail byte is dropped (truncated final unit),
        // not decoded as a trailing U+FFFD.
        (
            "74-fuzz-encoding-boms-utf16-odd-tail.mcr",
            "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
            0,
            &["DELAY", "MOUSE"],
        ),
    ];
    openrecorder_engine::register_command_parsers();
    for (name, want_text, want_fffd, want_cmds) in cases {
        let text = fixture_text(name);
        assert_eq!(&text, want_text, "{name} decoded text drifted");
        let fffd = text.chars().filter(|&c| c == '\u{FFFD}').count();
        assert_eq!(fffd, *want_fffd, "{name} U+FFFD count drifted");
        let cmds = mcr::parse_commands(&text).unwrap();
        let got: Vec<String> = cmds
            .iter()
            .map(|c| c.lock().unwrap().command_name().to_string())
            .collect();
        assert_eq!(&got, want_cmds, "{name} command names drifted");
    }
}

/// UTF-16LE/BE and UTF-32LE without BOM are sniffed from their NUL
/// pattern (data-loss rescue — `StreamReader` would open these EMPTY)
/// and parse; the misdetected encodings still decode to NUL-riddled
/// text where every line is unknown -> `Ok([])` (EMPTY_OK_FIXTURES
/// members).
/// VERIFY: `FF FE 00 00` — whether .NET `StreamReader` detects UTF-32 at
/// all is itself unverified; this implementation sniffs UTF-32LE first.
#[test]
fn fuzz74_no_bom_encodings_sniff_or_parse_to_zero() {
    openrecorder_engine::register_command_parsers();
    for name in [
        "74-fuzz-encoding-boms-utf16be-nobom.mcr",
        "74-fuzz-encoding-boms-utf16le-nobom.mcr",
        "74-fuzz-encoding-boms-utf32le-nobom.mcr",
    ] {
        let text = fixture_text(name);
        assert_eq!(text, "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n", "{name}");
        let cmds = mcr::parse_commands(&text).unwrap();
        assert_eq!(cmds.len(), 2, "{name}: expected DELAY + MOUSE");
    }
    for name in ["74-fuzz-encoding-boms-utf16-nul-first.mcr"] {
        let text = fixture_text(name);
        let cmds = mcr::parse_commands(&text).unwrap();
        assert!(cmds.is_empty(), "{name}: expected 0 commands");
    }
    // The UTF-32LE-misdetection trap decodes to CJK garbage, not UTF-16.
    let text = fixture_text("74-fuzz-encoding-boms-utf16-nul-first.mcr");
    assert!(text.contains('\u{FFFD}'), "nul-first decode lost FFFDs");
}

/// `74-fuzz-encoding-boms-invalid-utf8.bin` — invalid UTF-8 byte battery
/// (overlong, surrogate-in-UTF-8, truncated, 5-byte, `F8`, `FF`,
/// >U+10FFFF). Not a `.mcr` so the corpus scanners skip it; wired here.
/// Each invalid byte now decodes as Windows-1252 (data-loss rescue), so
/// no U+FFFD is produced at all.
#[test]
fn fuzz74_invalid_utf8_bin_decodes_cp1252_and_aborts() {
    openrecorder_engine::register_command_parsers();
    let text = fixture_text("74-fuzz-encoding-boms-invalid-utf8.bin");
    let fffd = text.chars().filter(|&c| c == '\u{FFFD}').count();
    assert_eq!(fffd, 0, "invalid-utf8.bin U+FFFD count drifted");
    // Lines 1-2 start with cp1252 garbage -> unknown -> skip; line 3
    // `DELAY : 7<cp1252>` fails int.Parse -> whole-file abort.
    assert_file_aborts_at("74-fuzz-encoding-boms-invalid-utf8.bin", 3);
}

// ---------------------------------------------------------------------------
// 75 — int.Parse/int.TryParse form battery (proposal 75, [VERIFY] native
// digits and whitespace classes).
// ---------------------------------------------------------------------------

/// Sign/space/tab/double-sign forms, i32/u32 boundaries, fullwidth and
/// Arabic-Indic digits, embedded VT/FF, delay-prefix TryParse edges and
/// the i64-stored WAIT timeouts abs-ing past i32 exactly. VERIFY: .NET `int.Parse`/`uint.Parse` accept
/// NATIVE digits (fullwidth `５`, Arabic-Indic `٥`) where Rust rejects —
/// lines 29-32/46-47 error here but may PARSE on the real binary.
#[test]
fn fuzz75_int_forms_file_aborts_at_line_9() {
    assert_file_aborts_at("75-fuzz-int-forms.mcr", 9); // `DELAY : ++5`
}

#[test]
fn fuzz75_int_forms_per_line_spot_checks() {
    openrecorder_engine::register_command_parsers();
    let ls = lines("75-fuzz-int-forms.mcr");
    assert_eq!(ls.len(), 65);
    let outcome = |i: usize| -> String {
        match mcr::parse_commands(&ls[i - 1]) {
            Ok(cmds) => format!("OK {:?}", to_lines(&cmds)),
            Err(_) => "ERR".to_string(),
        }
    };
    // Signs/whitespace normalize through int.Parse.
    assert_eq!(outcome(1), r#"OK ["DELAY : 5"]"#); // +5
    assert_eq!(outcome(3), r#"OK ["DELAY : 0"]"#); // -0
    assert_eq!(outcome(17), r#"OK ["DELAY : -42"]"#); // tab + -42
                                                      // i32 boundaries.
    assert_eq!(outcome(19), r#"OK ["DELAY : 2147483647"]"#);
    assert_eq!(outcome(23), r#"OK ["DELAY : -2147483648"]"#);
    assert_eq!(outcome(21), "ERR"); // 2147483648
    assert_eq!(outcome(25), "ERR"); // -2147483649
                                    // Double signs / sign-space / overflow all fail int.Parse.
    for i in [9, 10, 11, 12, 13, 14, 15, 16, 27, 28] {
        assert_eq!(outcome(i), "ERR", "75:{i}");
    }
    // VERIFY [VERIFY-pending]: native digits — .NET int.Parse accepts
    // fullwidth ５ and Arabic-Indic ٥; this implementation rejects both.
    assert_eq!(outcome(29), "ERR"); // DELAY : ５
    assert_eq!(outcome(31), "ERR"); // DELAY : ٥
    assert_eq!(outcome(30), "ERR");
    assert_eq!(outcome(32), "ERR");
    // Embedded VT/FF are trimmed like .NET white space -> parse as 5.
    assert_eq!(outcome(33), r#"OK ["DELAY : 5"]"#); // 5\x0b
    assert_eq!(outcome(35), r#"OK ["DELAY : 5"]"#); // 5\x0c
                                                    // uint.Parse color: u32::MAX ok, +1/-1/-0001/native digits fail.
    assert_eq!(
        outcome(41),
        r#"OK ["IF PIXEL COLOR EQUALS : 10 : 20 : 4294967295 : 0"]"#
    );
    assert_eq!(
        outcome(45),
        r#"OK ["IF PIXEL COLOR EQUALS : 10 : 20 : 4294967295 : 0"]"#
    ); // +4294967295
    for i in [42, 43, 44, 46, 47] {
        assert_eq!(outcome(i), "ERR", "75:{i}");
    }
    // SHUTDOWN int.Parse: i32 extremes/signs.
    assert_eq!(outcome(48), r#"OK ["SHUTDOWN : 5"]"#);
    assert_eq!(outcome(50), "ERR"); // 2147483648
    assert_eq!(outcome(51), r#"OK ["SHUTDOWN : -2147483648"]"#);
    // Delay-prefix TryParse: leading space ok, `-0`/overflow/`++5`
    // consume-or-reject leaving ZERO commands (VERIFY: the specified prefix
    // path emits the delay then re-parses the bare `DELAY` remainder —
    // this implementation yields `DELAY : 5` for ` 5 : DELAY` but nothing for
    // `-0 : DELAY`; pin and verify).
    assert_eq!(outcome(54), r#"OK ["DELAY : 5"]"#); // " 5 : DELAY"
    assert_eq!(outcome(55), r#"OK ["DELAY : 5"]"#); // "+5 : DELAY"
    assert_eq!(outcome(56), r#"OK []"#); // "-0 : DELAY"
    assert_eq!(outcome(57), r#"OK []"#); // "2147483648 : DELAY"
    assert_eq!(outcome(58), r#"OK ["DELAY : 2147483647"]"#);
    assert_eq!(outcome(59), r#"OK []"#); // "++5 : DELAY"
    assert_eq!(outcome(60), r#"OK ["DELAY : 5"]"#); // "5  : DELAY"
                                                    // The i64-stored WAIT timeouts abs past i32 exactly:
                                                    // no flip to wait-forever 0, no load abort.
    assert_eq!(
        outcome(61),
        r#"OK ["WAIT FOR : t : appear : 2147483648 : 0"]"#
    );
    assert_eq!(
        outcome(62),
        r#"OK ["WAIT FOR PROCESS : p : disappear : 2147483648 : 1"]"#
    );
    assert_eq!(
        outcome(63),
        r#"OK ["WAIT FOR USER : 65 : 2 : 0 : 2147483648"]"#
    );
    // Partial WAIT FOR tails: ms kept when array[3] parses, both fields
    // discarded on bad ms.
    assert_eq!(outcome(64), r#"OK ["WAIT FOR : t : appear : 500 : 0"]"#);
    assert_eq!(outcome(65), r#"OK ["WAIT FOR : t : appear : 0 : 0"]"#);
}

// ---------------------------------------------------------------------------
// 76 — field-count matrix (proposal 76): 37 keywords x 0-8 empty fields
// plus targeted tails. Generated file; per-line outcomes pinned as
// aggregate counts + spot checks.
// ---------------------------------------------------------------------------

/// Per-line FILE-entry outcomes for the generated matrix: 248 lines
/// produce commands, 110 abort with ParseError, 0 skip (every non-empty
/// line either matches a field keyword or parses; bare blank-detail
/// displayed rows load at their empty defaults, and trailing blank
/// displayed columns no longer abort short forms). VERIFY: several keyword ctors
/// have try/catch tails whose C# swallow-vs-port behaviour should be
/// diffed against the reference switch.
#[test]
fn fuzz76_field_counts_per_line_aggregates() {
    openrecorder_engine::register_command_parsers();
    let text = fixture_text("76-fuzz-field-counts.mcr");
    let mut parse = 0usize;
    let mut skip = 0usize;
    let mut abort = 0usize;
    for line in mcr::csharp_lines(&text) {
        if line.trim().is_empty() {
            continue;
        }
        match mcr::parse_commands(line) {
            Ok(cmds) if cmds.is_empty() => skip += 1,
            Ok(_) => parse += 1,
            Err(_) => abort += 1,
        }
    }
    assert_eq!((parse, skip, abort), (248, 0, 110));

    // Spot checks on the generated shapes (content-based, not indices —
    // the file is generated).
    let ls = lines("76-fuzz-field-counts.mcr");
    assert_eq!(ls.len(), 358);
    // BARE field keywords (k=0 — the line contains no `" : "` at
    // all): blank-detail displayed rows load at their empty
    // defaults; only keywords whose detail column is never blank
    // abort on the first missing `array[n]`.
    let bare = ls.iter().filter(|l| !l.contains(" : ")).count();
    assert_eq!(bare, 37, "expected 37 bare-keyword lines");
    for line in ls.iter().filter(|l| !l.contains(" : ")) {
        if matches!(
            line.as_str(),
            "DELAY"
                | "Mouse"
                | "Keyboard"
                | "INCREMENT CLIPBOARD"
                | "REPEAT"
                | "WAIT FOR USER"
                | "WAIT FOR"
                | "IF CLIPBOARD EQUALS"
                | "IF ITERATION EQUALS"
                | "IF PIXEL COLOR EQUALS"
                | "IF PIXEL FOUND"
                | "SHUTDOWN"
                | "MOVE WINDOW"
                | "FIND PIXEL"
        ) {
            assert!(mcr::parse_commands(line).is_err(), "{line:?} should abort");
        } else {
            assert_eq!(mcr::parse_commands(line).unwrap().len(), 1, "{line:?}");
        }
    }
    // `DELAY : ` / `DELAY :  : ` (empty ms field) abort on int.Parse("").
    for line in ["DELAY : ", "DELAY :  : "] {
        assert!(
            ls.iter().any(|l| l == line),
            "missing generated line {line:?}"
        );
        assert!(mcr::parse_commands(line).is_err(), "{line:?}");
    }
    // Empty-middle fields that DON'T feed int.Parse still produce a
    // command (e.g. `TYPE TEXT :  : ` keeps an empty-ish payload path).
    let cmds = mcr::parse_commands("TYPE TEXT :  : ").unwrap();
    assert_eq!(cmds.len(), 1);
    // The two full-length hex-colour tails load as that colour (the
    // dialog/list spelling); the short FIND PIXEL tails still abort
    // on their missing rect fields.
    for line in [
        "FIND PIXEL : FF0000 : 0 : 1 : 1 : 2 : 3 : 4",
        "IF PIXEL FOUND : FF0000 : 0 : 1 : 1 : 2 : 3 : 4",
    ] {
        assert!(ls.iter().any(|l| l == line), "missing tail {line:?}");
        let cmds = mcr::parse_commands(line).unwrap();
        assert!(to_lines(&cmds)[0].contains(" : 16711680 : "), "{line:?}");
    }
    assert!(mcr::parse_commands("FIND PIXEL : FF0000 : 0 : 1 : 1").is_err());
}

// ---------------------------------------------------------------------------
// 77 — R/C coordinate-prefix battery (proposal 77).
// ---------------------------------------------------------------------------

/// `parse_mouse`/`pixel_xy` prefix rules: the X field's `R`/`C` prefix
/// sets coordinates_mode for BOTH axes and Y is then read via a BLIND
/// `Substring(1)` — `Mouse : R10 : 20` yields Y=0 (`"20"` -> `"0"`),
/// `Mouse : R10 : 5` yields `""` -> int.Parse error. X-only prefixes: a
/// plain X with `R`/`C` Y fails int.Parse. The fixture's `FF0000`
/// colour loads as the dialog/list hex spelling, so the
/// `IF PIXEL COLOR EQUALS` coord matrix is observable too: only the
/// `R`-prefix (no `C` mode there) and plain forms with a surviving Y
/// parse. VERIFY the lone-surrogate Y (`😀` ->
/// U+FFFD vs C# UTF-16 lone surrogate) and non-BMP boundary.
#[test]
fn fuzz77_coord_prefixes_per_line_aggregates() {
    openrecorder_engine::register_command_parsers();
    let ls = lines("77-fuzz-coord-prefixes.mcr");
    assert_eq!(ls.len(), 140);
    let mut ok = 0usize;
    let mut err = 0usize;
    for line in &ls {
        match mcr::parse_commands(line) {
            Ok(cmds) if cmds.is_empty() => {}
            Ok(_) => ok += 1,
            Err(_) => err += 1,
        }
    }
    // 12 Mouse + 8 IF PIXEL COLOR EQUALS lines parse (hex `FF0000`
    // loads as that colour); the other 62 IF lines abort on coords —
    // 62 + 58 Mouse errors = 120.
    assert_eq!((ok, err), (20, 120));

    // The load-bearing quirks, pinned by line content.
    let find = |needle: &str| -> usize { ls.iter().position(|l| l.contains(needle)).unwrap() + 1 };
    let outcome = |i: usize| -> Vec<String> {
        match mcr::parse_commands(&ls[i - 1]) {
            Ok(cmds) => to_lines(&cmds),
            Err(_) => vec!["<ERR>".to_string()],
        }
    };
    // X `R` prefix -> Y read blind Substring(1): "20" -> 0, "R5" -> 5.
    assert_eq!(
        outcome(find("Mouse : R10 : 20 :")),
        vec!["Mouse : R10 : R0 : Click : 0 : 0 : 0"]
    );
    assert_eq!(
        outcome(find("Mouse : R10 : R20 :")),
        vec!["Mouse : R10 : R20 : Click : 0 : 0 : 0"]
    );
    // Y "5" -> Substring(1) = "" -> int.Parse error.
    assert_eq!(outcome(find("Mouse : R10 : 5 :")), vec!["<ERR>"]);
    // `R+5`/`R 5` X forms strip only the leading 'R'.
    assert_eq!(
        outcome(find("Mouse : R+5 : 20 :")),
        vec!["Mouse : R5 : R0 : Click : 0 : 0 : 0"]
    );
    assert_eq!(
        outcome(find("Mouse : R 5 : R5 :")),
        vec!["Mouse : R5 : R5 : Click : 0 : 0 : 0"]
    );
    // Plain X + prefixed Y -> int.Parse on the raw Y.
    assert_eq!(outcome(find("Mouse : 10 : R20 :")), vec!["<ERR>"]);
    // `C` prefix works symmetrically on Mouse.
    assert_eq!(
        outcome(find("Mouse : C10 : C20 :")),
        vec!["Mouse : C10 : C20 : Click : 0 : 0 : 0"]
    );
    assert_eq!(
        outcome(find("Mouse : C10 : 20 :")),
        vec!["Mouse : C10 : C0 : Click : 0 : 0 : 0"]
    );
    // Bare `R`/`C`/`RR`/`r` prefixes all fail.
    for needle in [
        "Mouse : R : 5 :",
        "Mouse : C : 5 :",
        "Mouse : RR : 5 :",
        "Mouse : r : 5 :",
        "Mouse : 😀R10 : 20 :",
    ] {
        assert_eq!(outcome(find(needle)), vec!["<ERR>"], "{needle}");
    }
    // IF PIXEL COLOR EQUALS: the hex colour loads (re-saved decimal)
    // when the coords survive; `C` has no mode here and a bare `r`
    // has no digits, so those still abort.
    assert_eq!(
        outcome(find("IF PIXEL COLOR EQUALS : R10 : R5 :")),
        vec!["IF PIXEL COLOR EQUALS : R10 : R5 : 16711680 : 0"]
    );
    assert_eq!(
        outcome(find("IF PIXEL COLOR EQUALS : 10 : 20 :")),
        vec!["IF PIXEL COLOR EQUALS : 10 : 20 : 16711680 : 0"]
    );
    for needle in [
        "IF PIXEL COLOR EQUALS : C10 : 20 :",
        "IF PIXEL COLOR EQUALS : r : 20 :",
        "IF PIXEL COLOR EQUALS : 10 : R20 :",
    ] {
        assert_eq!(outcome(find(needle)), vec!["<ERR>"], "{needle}");
    }
}

// ---------------------------------------------------------------------------
// 78 — separator battery (proposal 78) + paste entry.
// ---------------------------------------------------------------------------

/// Exact `" : "` splitting: missing/tab/NBSP/fullwidth separators
/// yield unknown lines (extra padding around the keyword itself
/// parses); `"GOTO :"` strips the trailing
/// `" :"` -> bare GOTO -> array[1] abort while `"GOTO : "` keeps an
/// empty label field -> PARSE. Exotic-whitespace-only lines are skipped
/// by `trim().is_empty()`; embedded NUL/VT/FF survive into fields.
/// VERIFY: Rust `trim` whitespace set vs .NET `IsNullOrWhiteSpace`/
/// `Trim` (U+0085/U+2028/U+2029/U+2007/U+3000 are trimmed here).
#[test]
fn fuzz78_separators_per_line() {
    assert_line_outcomes(
        "78-fuzz-separators.mcr",
        &[
            Outcome::Ok(&["DELAY : 5"]), // "DELAY  :  5" keyword padding
            // Hand-authored separator spellings load instead of
            // dropping the command: tabs, missing space on either
            // side of the colon, NBSP padding.
            Outcome::Ok(&["DELAY : 5"]), // "DELAY\t:\t5" tabs
            Outcome::Ok(&["DELAY : 5"]), // "DELAY :5"
            Outcome::Ok(&["DELAY : 5"]), // "DELAY: 5"
            Outcome::Skip,               // "DELAY :: 5" escaped separator
            Outcome::Ok(&["DELAY : 5"]), // "DELAY\u{a0}:\u{a0}5" NBSP
            Outcome::Skip,               // "DELAY：：5" fullwidth colon
            Outcome::Err,                // "GOTO :" -> strip -> bare GOTO
            Outcome::Ok(&["GOTO : "]),   // "GOTO : " -> empty label ""
            Outcome::Ok(&["GOTO :  "]),  // "GOTO :  " -> label " "
            Outcome::Skip,               // "X : Y : :" unknown keyword
            Outcome::Skip,               // "ENDIF :"
            Outcome::Skip,               // "ENDIF ::"
            Outcome::Skip,               // "PASTE :"
            Outcome::Skip,               // "PASTE : "
            Outcome::Skip,               // "ENDIF : "
            Outcome::Skip,               // " : x" empty fields[0]
            Outcome::Skip,               // " :"
            Outcome::Skip,               // " : "
            Outcome::Skip,               // " :  " (trims to ":" — still a line)
            Outcome::Skip,               // " : : "
            Outcome::Skip,               // " : : :"
            // " Mouse : ..." / "\tDELAY : 5": keyword padding parses.
            Outcome::Ok(&["Mouse : 1 : 2 : Click : 0 : 0 : 0"]),
            Outcome::Ok(&["DELAY : 5"]),
            // "  5 : Mouse : ..." -> delay prefix TryParse trims ->
            // DELAY : 5 + Mouse.
            Outcome::Ok(&["DELAY : 5", "Mouse : 1 : 2 : Click : 0 : 0 : 0"]),
            Outcome::Blank,                        // "\u{a0}" NBSP-only
            Outcome::Skip,                         // "\u{200b}" ZWSP is NOT whitespace -> unknown
            Outcome::Blank,                        // "\u{2007}"
            Outcome::Blank,                        // "\u{3000}"
            Outcome::Blank,                        // "\u{85}"
            Outcome::Blank,                        // "\u{2028}"
            Outcome::Blank,                        // "\u{2029}"
            Outcome::Ok(&["DELAY : 5"]), // "DELAY : 5\0" trailing NUL tolerated (TrailingZeros)
            Outcome::Skip,               // "DELAY\0 : 5" NUL inside keyword
            Outcome::Ok(&["TYPE TEXT : a\u{b}b"]), // VT survives in payload
            Outcome::Ok(&["TYPE TEXT : a\u{c}b"]), // FF survives in payload
            Outcome::Blank,              // "\u{b}"
            Outcome::Blank,              // "\u{c}"
            Outcome::Skip,               // "WAIT FOR CURSOR : x" fields[0] mismatch
            Outcome::Skip,               // "WAIT FOR CURSOR :"
            Outcome::Ok(&["DELAY : 5"]), // "DELAY : 5 :" trailing " :" strip
            // Trailing blank displayed columns after the shown
            // milliseconds load as the plain delay.
            Outcome::Ok(&["DELAY : 5"]), // "DELAY : 5 : :"
            Outcome::Ok(&["DELAY : 5"]), // "DELAY : 5 :  :  "
        ],
    );
}

/// PASTE entry (`parse_command_string_auto` on `line.trim()`):
/// `" Mouse : ..."`/`"\tDELAY : 5"` parse, as they now do on the
/// file entry too. `"GOTO : "` trims to `"GOTO :"` ->
/// trailing-`" :"` strip -> bare GOTO -> abort (the file entry's
/// untrimmed `"GOTO : "` keeps an empty label and PARSES — asymmetry).
/// No `<int> : ` delay prefix on this path: `"  5 : Mouse : ..."` trims
/// to `"5 : Mouse : ..."` which is unknown.
#[test]
fn fuzz78_paste_entry_trims_and_has_no_delay_prefix() {
    openrecorder_engine::register_command_parsers();
    for (input, want) in [
        (
            " Mouse : 1 : 2 : Click",
            Some("Mouse : 1 : 2 : Click : 0 : 0 : 0"),
        ),
        ("\tDELAY : 5", Some("DELAY : 5")),
        ("  5 : Mouse : 1 : 2 : Click", None), // no delay prefix in paste
        ("\u{a0}", None),
        ("\u{200b}", None),
        ("DELAY\u{0} : 5", None),
    ] {
        let got = mcr::parse_command_string_auto(input.trim()).unwrap();
        match (got, want) {
            (Some(c), Some(w)) => {
                assert_eq!(c.lock().unwrap().to_line(), w, "{input:?}")
            }
            (None, None) => {}
            (Some(c), None) => panic!(
                "{input:?}: expected None, got {}",
                c.lock().unwrap().to_line()
            ),
            (None, Some(w)) => panic!("{input:?}: expected {w:?}, got None"),
        }
    }
    // `GOTO : ` paste-trims to `GOTO :` -> ERR (file entry parses it).
    assert!(mcr::parse_command_string_auto("GOTO : ".trim()).is_err());
    // Trailing NUL after the number is tolerated (TrailingZeros).
    assert!(mcr::parse_command_string_auto("DELAY : 5\u{0}".trim()).is_ok());
}

// ---------------------------------------------------------------------------
// 79 — per-family escape battery (valid corpus member).
// ---------------------------------------------------------------------------

/// Valid fixture (33 commands, pinned in `corpus_roundtrip.rs`). Pins the
/// escape asymmetries: `unescape_text` (`{#crlf#}` then ` :: `) applies
/// to TYPE TEXT/SET CLIPBOARD/IF CLIPBOARD/IF MESSAGE payloads;
/// `unescape_title` to window titles; `unescape_csharp` to RUN CSHARP;
/// NONE to LABEL/COMMENT/GOTO — and both `LABEL : a : b` and
/// `GOTO : a : b` keep the whole `"a : b"` (raw last field, so a
/// label containing the separator stays addressable).
#[test]
fn fuzz79_escapes_command_lines() {
    openrecorder_engine::register_command_parsers();
    let text = fixture_text("79-fuzz-escapes.mcr");
    let cmds = mcr::parse_commands(&text).unwrap();
    assert_eq!(cmds.len(), 33);
    let got = to_lines(&cmds);
    // Malformed/case/nested `{#crlf#}` variants stay literal.
    for literal in [
        "TYPE TEXT : {#crlf",
        "TYPE TEXT : {#CRLF#}",
        "TYPE TEXT : {#crlf##}",
        "TYPE TEXT : {{#crlf#}}",
    ] {
        assert!(got.iter().any(|l| l == literal), "missing {literal}");
    }
    // `a  ::  b` (double spaces) does NOT match `" :: "` -> literal.
    assert!(got.iter().any(|l| l == "TYPE TEXT : a  ::  b"));
    // SET CLIPBOARD prompt flag clears Text (C# setter quirk).
    assert!(
        got.contains(&"SET CLIPBOARD :  : 1 : prompt".to_string()),
        "{got:?}"
    );
    // LABEL/COMMENT/GOTO keep escapes RAW.
    assert!(got.contains(&"LABEL : a{#crlf#}b :: c".to_string()));
    assert!(got.contains(&"COMMENT : a{#crlf#}b :: c".to_string()));
    assert!(got.contains(&"GOTO : a{#crlf#}b".to_string()));
    assert!(got.contains(&"GOTO : a :: b".to_string()));
    // LABEL and GOTO both keep the whole `"a : b"` raw tail.
    assert!(got.contains(&"LABEL : a : b".to_string()));
    assert!(got.contains(&"GOTO : a : b".to_string()));
    assert!(!got.contains(&"GOTO : a".to_string()));
}

// ---------------------------------------------------------------------------
// 80 — bare-keyword suffix + LABEL/COMMENT offset battery.
// ---------------------------------------------------------------------------

/// Bare-keyword exact-match matrix and the `Substring(8)`/`Substring(10)`
/// offset quirks: bare `LABEL`/`COMMENT` load empty (blank-detail
/// displayed rows), `LABELX`/`LABELXX` (<8 chars) abort;
/// `LABELXXX` (len 9 -> Substring(8) = "X"... wait len 9 gives "XX"?) —
/// pin this implementation's actual labels: `LABELXXX` -> empty, `LABELXXXX` ->
/// "X", `LABEL: x`/`LABELLED`/`LABEL😀 : e` produce boundary-eaten
/// payloads. VERIFY the specified `Substring` char-vs-UTF16-unit boundary on
/// the non-BMP `LABEL😀` line.
#[test]
fn fuzz80_keywords_bare_and_offsets() {
    openrecorder_engine::register_command_parsers();
    let ls = lines("80-fuzz-keywords.mcr");
    assert_eq!(ls.len(), 65);
    let mut parse = 0usize;
    let mut skip = 0usize;
    let mut abort = 0usize;
    for line in &ls {
        match mcr::parse_commands(line) {
            Ok(cmds) if cmds.is_empty() => skip += 1,
            Ok(_) => parse += 1,
            Err(_) => abort += 1,
        }
    }
    // 41 lines produce >=1 command, 15 skip (unknown/bare-colon-suffix),
    // 9 abort (LABEL/COMMENT offset forms + never-blank bare field
    // keywords; blank-detail bare rows load at empty defaults).
    assert_eq!((parse, skip, abort), (41, 15, 9));

    // Index map (0-based `ls`): lines 1-25 are the bare/suffix matrix,
    // 26-36 LABEL offsets, 37-46 COMMENT offsets, 47-53 delay-prefix
    // forms, 54-65 bare field keywords (never-blank ones abort;
    // blank-detail rows load).
    // Bare keywords with a colon/word suffix parse to nothing — the
    // bare match precedes the `" :"` strip. (Padding/case variants
    // at 1, 2, 5, 8, 13, 16, 24 parse; see the counts above.)
    for i in [3usize, 4, 6, 9, 10, 11, 14, 15, 17, 18, 19, 20, 21, 22, 23] {
        assert!(
            mcr::parse_commands(&ls[i]).unwrap().is_empty(),
            "80:{} {:?} should skip",
            i + 1,
            ls[i]
        );
    }
    // Exact bare keywords DO parse.
    assert_eq!(to_lines(&mcr::parse_commands(&ls[0]).unwrap()), ["ENDIF"]);
    assert_eq!(to_lines(&mcr::parse_commands(&ls[7]).unwrap()), ["PASTE"]);
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[12]).unwrap()),
        ["EXIT LOOP"]
    );
    // LABEL offsets: bare "LABEL" is the blank-detail displayed
    // row and loads empty; longer short forms still abort.
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[25]).unwrap()),
        ["LABEL : "]
    );
    assert!(mcr::parse_commands(&ls[26]).is_err()); // "LABELX"
    assert!(mcr::parse_commands(&ls[27]).is_err()); // "LABELXX"
                                                    // Boundary-eaten payloads — VERIFY against `Substring(8)` on the
                                                    // non-BMP `LABEL😀` line (UTF-16 units vs chars).
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[28]).unwrap()),
        ["LABEL : "] // "LABELXXX"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[29]).unwrap()),
        ["LABEL : X"] // "LABELXXXX"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[30]).unwrap()),
        ["LABEL : "] // "LABEL: x"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[31]).unwrap()),
        ["LABEL : _space"] // "LABEL:no_space"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[32]).unwrap()),
        ["LABEL : "] // "LABELLED"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[33]).unwrap()),
        ["LABEL : x"] // "LABEL : x"
    );
    // "LABEL   : spaced" -> Substring(8) eats into the spaces -> ": spaced".
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[34]).unwrap()),
        ["LABEL : : spaced"]
    );
    // Non-BMP `LABEL😀 : e` — VERIFY UTF-16-unit vs char Substring.
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[35]).unwrap()),
        ["LABEL : : e"]
    );
    // COMMENT offsets: bare "COMMENT" loads empty like LABEL.
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[36]).unwrap()),
        ["COMMENT : "]
    );
    assert!(mcr::parse_commands(&ls[37]).is_err()); // "COMMENTX"
    assert!(mcr::parse_commands(&ls[38]).is_err()); // "COMMENTXX"
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[39]).unwrap()),
        ["COMMENT : "] // "COMMENTXXX"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[40]).unwrap()),
        ["COMMENT : X"] // "COMMENTXXXX"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[41]).unwrap()),
        ["COMMENT : XXX"] // "COMMENTXXXXXX"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[42]).unwrap()),
        ["COMMENT : "] // "COMMENT: x"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[43]).unwrap()),
        ["COMMENT : _space"] // "COMMENT:no_space"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[44]).unwrap()),
        ["COMMENT : : x"] // "COMMENTED : x"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[45]).unwrap()),
        ["COMMENT : y"] // "COMMENT : y"
    );
    // Delay-prefix + prefix-match commands (i=46..52).
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[46]).unwrap()),
        ["DELAY : 3", "LABEL : "] // "3 : LABELfoo"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[47]).unwrap()),
        ["DELAY : 3", "COMMENT : "] // "3 : COMMENTbar"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[48]).unwrap()),
        ["DELAY : 3", "LABEL : x"] // "3 : LABEL : x"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[49]).unwrap()),
        ["PASTE"] // "0 : PASTE" — 0 prefix consumed, no delay emitted
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[50]).unwrap()),
        ["DELAY : 5", "Mouse : 1 : 2 : Click : 0 : 0 : 0"] // " 5 : Mouse..."
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[51]).unwrap()),
        ["DELAY : 5"] // "+5 : DELAY"
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[52]).unwrap()),
        ["GOTO : l"] // "-0 : GOTO : l"
    );
    // Bare field keywords (i=53..64): never-blank ones abort on
    // missing array[n]; blank-detail rows (GOTO/PLAY MACRO/TYPE
    // TEXT, i=55/58/59) and name-only rows (i=62..64) load, as
    // does i=57 `"GOTO : "` (empty label field).
    for i in 53..ls.len() {
        if matches!(i, 55 | 57 | 58 | 59) || i >= 62 {
            continue;
        }
        let line = &ls[i];
        if line.trim().is_empty() {
            continue;
        }
        assert!(mcr::parse_commands(line).is_err(), "80:{} {line:?}", i + 1);
    }
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[57]).unwrap()),
        ["GOTO : "] // "GOTO : " -> empty label ""
    );
}

// ---------------------------------------------------------------------------
// 81 — unknown-line handling (proposal 81).
// ---------------------------------------------------------------------------

/// Rust SKIPS unknown lines where the specified `ReadCommandsFromFile` adds the
/// factory's null to the list and later NREs — a documented divergence
/// (mcr.rs:303-307 area). This fixture pins which lines the PORT treats
/// as unknown-skip vs field-keyword abort: never-blank bare field
/// keywords abort (missing `array[n]`), blank-detail bare rows
/// load empty, everything else — including `abortkey=Esc`
/// compiled-trailer lines, empty `fields[0]`, CJK keywords, embedded
/// NUL and over-long tails that still parse — skips.
#[test]
fn fuzz81_unknowns_per_line() {
    assert_line_outcomes(
        "81-fuzz-unknowns.mcr",
        &[
            Outcome::Skip,                  // NOTACOMMAND
            Outcome::Skip,                  // notacommand (case)
            Outcome::Skip,                  // abortkey=Esc compiled-EXE trailer
            Outcome::Skip,                  // FUTURE COMMAND : x
            Outcome::Skip,                  // OPENRECORDER v2
            Outcome::Skip,                  // DELAYX : 5 (prefix but not keyword)
            Outcome::Skip,                  // " : x" empty fields[0]
            Outcome::Skip,                  // " :"
            Outcome::Skip,                  // " : "
            Outcome::Blank,                 // ""
            Outcome::Err,                   // bare DELAY
            Outcome::Err,                   // bare Mouse
            Outcome::Err,                   // bare Keyboard
            Outcome::Ok(&["TYPE TEXT : "]), // bare TYPE TEXT loads empty
            Outcome::Ok(&["GOTO : "]),      // bare GOTO loads empty
            Outcome::Skip,                  // "ENDIF extra" — bare match needs exact
            Outcome::Ok(&["LABEL : "]),     // bare LABEL loads empty
            Outcome::Ok(&["COMMENT : "]),   // bare COMMENT loads empty
            Outcome::Skip,                  // "WAIT FOR CURSOR extra"
            Outcome::Skip,                  // "PASTE extra"
            Outcome::Skip,                  // "0x1F600"
            Outcome::Skip,                  // "中文 : 命令"
            Outcome::Skip,                  // "NULL\0BYTE"
            Outcome::Err,                   // Mouse over-long tail -> int.Parse("here")
        ],
    );
}

// ---------------------------------------------------------------------------
// 82 — pathological sizes (proposal 82).
// ---------------------------------------------------------------------------

/// ~3.8MB / 100 008 lines. File parse aborts at line 4 — the 1MB
/// `FIND IMAGE` base64-of-'A's payload fails image decode BEFORE the
/// 100k `DELAY : 1` tail is reached (intentional: pins first-error line
/// ordering). `parse_commands_lossy` therefore yields exactly the first
/// three commands (60k-separator GOTO, 10k-separator Mouse, 1MB LABEL).
/// The huge-but-valid lines (1MB LABEL payload, 50k non-BMP chars,
/// 500KB TYPE TEXT) are asserted individually below.
#[test]
fn fuzz82_huge_file_aborts_at_line_4_and_lossy_keeps_prefix() {
    openrecorder_engine::register_command_parsers();
    assert_file_aborts_at("82-fuzz-huge.mcr", 4);
    let text = fixture_text("82-fuzz-huge.mcr");
    let lossy = mcr::parse_commands_lossy(&text);
    assert_eq!(lossy.len(), 3);
    let names: Vec<String> = lossy
        .iter()
        .map(|c| c.lock().unwrap().command_name().to_string())
        .collect();
    assert_eq!(names, ["GOTO", "MOUSE", "LABEL"]);
}

#[test]
fn fuzz82_huge_lines_parse_individually() {
    openrecorder_engine::register_command_parsers();
    let ls = lines("82-fuzz-huge.mcr");
    assert_eq!(ls.len(), 100_008);
    // Line 1: GOTO with 10k `" : lbl"` separators — the raw last
    // field keeps the whole tail as the label (round-trips verbatim).
    let cmds = mcr::parse_commands(&ls[0]).unwrap();
    assert_eq!(to_lines(&cmds), [ls[0].clone()]);
    // Line 2: Mouse with 10k extra tail fields — ignored past array[6].
    let cmds = mcr::parse_commands(&ls[1]).unwrap();
    assert_eq!(to_lines(&cmds), ["Mouse : 1 : 2 : Click : 0 : 0 : 0"]);
    // Line 3: 1MB LABEL payload (Substring boundary + storage).
    let cmds = mcr::parse_commands(&ls[2]).unwrap();
    assert_eq!(cmds.len(), 1);
    assert!(to_lines(&cmds)[0].len() > 1_000_000);
    // Line 5: alternating delay prefixes — only the FIRST is consumed.
    let cmds = mcr::parse_commands(&ls[4]).unwrap();
    assert_eq!(to_lines(&cmds), ["DELAY : 1"]);
    // Line 6: `5 : x : x : ...` — prefix 5 consumed, `x`-keyword remainder
    // is unknown -> just the delay? pinned actual: single command.
    let cmds = mcr::parse_commands(&ls[5]).unwrap();
    assert_eq!(cmds.len(), 1);
    // Line 7: 50k non-BMP chars in LABEL (UTF-16 substring boundary).
    let cmds = mcr::parse_commands(&ls[6]).unwrap();
    assert_eq!(cmds.len(), 1);
    // Line 8: 500KB TYPE TEXT round-trips.
    let cmds = mcr::parse_commands(&ls[7]).unwrap();
    assert_eq!(cmds.len(), 1);
    assert!(to_lines(&cmds)[0].len() > 500_000);
    // The 100k `DELAY : 1` tail lines each parse (spot check).
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[8]).unwrap()),
        ["DELAY : 1"]
    );
    assert_eq!(
        to_lines(&mcr::parse_commands(&ls[ls.len() - 1]).unwrap()),
        ["DELAY : 1"]
    );
}

// ---------------------------------------------------------------------------
// 83 — to_line -> parse round-trip battery (proposal 83).
// ---------------------------------------------------------------------------

/// File parse aborts at line 34 (the `Mouse : R5 : 6` blind-substring
/// quirk below). The `FIND PIXEL : FF0000` hex-colour lines 22-23 load
/// as that colour (the dialog/list spelling), negative rect included.
/// Lines 24-38 still parse individually and
/// pin the round-trip quirks: MOVE WINDOW `StateCode` swap (-1/3/99 ->
/// 0), REPEAT setter ordering (prompt flag zeroes the count), numeric
/// mouse discriminants (`999`->Other, `526`->HorizontalWheel), and the
/// `" :: "` escape round-trips.
#[test]
fn fuzz83_roundtrip_file_aborts_at_line_34() {
    assert_file_aborts_at("83-fuzz-roundtrip.mcr", 34);
}

#[test]
fn fuzz83_roundtrip_per_line_quirks() {
    openrecorder_engine::register_command_parsers();
    let ls = lines("83-fuzz-roundtrip.mcr");
    assert_eq!(ls.len(), 38);
    let outcome = |i: usize| -> Vec<String> {
        match mcr::parse_commands(&ls[i - 1]) {
            Ok(cmds) => to_lines(&cmds),
            Err(_) => vec!["<ERR>".to_string()],
        }
    };
    // Lines 1-21 parse (escape round-trips across every family).
    for i in 1..=21 {
        assert_ne!(outcome(i), vec!["<ERR>".to_string()], "83:{i}");
    }
    // Hex colours load as the dialog/list spelling, re-saved decimal;
    // the negative / near-overflow rect fields ride along verbatim.
    assert_eq!(
        outcome(22),
        vec!["FIND PIXEL : 16711680 : 0 : 1 : -10 : -20 : -5 : -1"]
    );
    assert_eq!(
        outcome(23),
        vec!["FIND PIXEL : 16711680 : 0 : 1 : 2147483640 : 0 : 2147483647 : 50"]
    );
    // MOVE WINDOW StateCode swap: -1/3/99 all serialize as 0
    //.
    assert_eq!(
        outcome(16),
        vec!["MOVE WINDOW : cap : 0 : 0 : -10 : -20 : -5 : -5"]
    );
    assert_eq!(
        outcome(19),
        vec!["MOVE WINDOW : cap : 0 : 0 : 0 : 0 : 0 : 0"]
    ); // state 3 -> 0
    assert_eq!(
        outcome(20),
        vec!["MOVE WINDOW : cap : 0 : 0 : 1 : 2 : 3 : 4"]
    ); // state 99 -> 0
    assert_eq!(
        outcome(21),
        vec!["MOVE WINDOW : cap : 0 : 0 : 1 : 2 : 3 : 4"]
    ); // state -1 -> 0
       // REPEAT: bare/minimal forms fill defaults; prompt flag (field 3 = 1)
       // ZEROES the count via the specified setter ordering quirk.
    assert_eq!(
        outcome(24),
        vec!["REPEAT : 5 : 0 : 0 : Enter the number of iterations: : 0 : 0"]
    );
    assert_eq!(
        outcome(25),
        vec!["REPEAT : 0 : 1 : 0 : Enter the number of iterations: : 0 : 0"]
    );
    assert_eq!(
        outcome(26),
        vec!["REPEAT : 0 : 0 : 1 : Enter the number of iterations: : 0 : 0"]
    );
    assert_eq!(
        outcome(27),
        vec!["REPEAT : 0 : 1 : 1 : prompt :: text : 0 : 0"]
    );
    assert_eq!(outcome(28), vec!["REPEAT : 0 : 1 : 1 : p : 1 : 9"]);
    assert_eq!(outcome(29), vec!["REPEAT : 5 : 0 : 0 : p : 0 : 0"]);
    assert_eq!(outcome(30), vec!["REPEAT : 0 : 1 : 1 : neg : 0 : 0"]);
    // Numeric mouse discriminants: 999/-3 stay Other(n) decimal,
    // 526 -> HorizontalWheel named event.
    assert_eq!(outcome(31), vec!["Mouse : 1 : 2 : 999 : 0 : 0 : 0"]);
    assert_eq!(outcome(32), vec!["Mouse : 1 : 2 : -3 : 0 : 0 : 0"]);
    assert_eq!(
        outcome(33),
        vec!["Mouse : 1 : 2 : HorizontalWheel : 0 : 0 : 0"]
    );
    // "Mouse : R5 : 6 : ..." — X R-prefix makes Y Substring(1): "6" -> ""
    // -> int.Parse error (same blind-substring quirk as 77).
    assert_eq!(outcome(34), vec!["<ERR>"]);
    // Tail commands still parse past the abort point.
    assert_eq!(outcome(35), vec!["DELAY : 0"]); // -0
    assert_eq!(outcome(36), vec!["INCREMENT CLIPBOARD : 42"]); // +42
    assert_eq!(outcome(37), vec!["SHUTDOWN : 2"]);
    assert_eq!(outcome(38), vec!["IF ITERATION EQUALS : 7 : 1"]);
}
