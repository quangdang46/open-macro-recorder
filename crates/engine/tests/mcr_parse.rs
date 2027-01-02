//! Integration tests: every `.mcr` fixture in `tests/fixtures/mcr/` parses
//! through the global `mcr::parse_commands` registry (auto-registered by
//! `command_parsers::register_all`), plus malformed-line `ParseError`
//! coverage from `16-malformed-edge.mcr`.

use std::collections::HashSet;

use openrecorder_engine::command::SharedCommand;
use openrecorder_engine::mcr::{self, ParseError};

fn names(cmds: &[SharedCommand]) -> Vec<String> {
    cmds.iter()
        .map(|c| c.lock().unwrap().command_name().to_string())
        .collect()
}

fn parse(path: &str) -> Result<Vec<SharedCommand>, ParseError> {
    // `File.OpenText` semantics: BOM sniff (UTF-8/UTF-16) + lossy decode —
    // required for the `45-utf8-bom`/`46-utf16le-bom` fixtures.
    let text = mcr::read_text_csharp(path).unwrap();
    mcr::parse_commands(&text)
}

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/mcr");

/// Every valid fixture parses without error and yields commands.
#[test]
fn all_valid_fixtures_parse() {
    for entry in std::fs::read_dir(FIXTURE_DIR).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "mcr") {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if matches!(
                name.as_str(),
                "16-malformed-edge.mcr"
                    | "21-edge-errors.mcr"
                    | "59-parse-error-edges.mcr"
                    // W4 fuzz fixtures: abort-at-first-bad-line (covered by
                    // `fuzz_fixtures.rs`) and decode-to-zero-command encodings.
                    | "70-fuzz-culture-ignorable.mcr"
                    | "71-fuzz-enumparse-events.mcr"
                    | "72-fuzz-image-payloads.mcr"
                    | "75-fuzz-int-forms.mcr"
                    | "76-fuzz-field-counts.mcr"
                    | "77-fuzz-coord-prefixes.mcr"
                    | "78-fuzz-separators.mcr"
                    | "80-fuzz-keywords.mcr"
                    | "81-fuzz-unknowns.mcr"
                    | "82-fuzz-huge.mcr"
                    | "83-fuzz-roundtrip.mcr"
                    | "74-fuzz-encoding-boms-utf16-nul-first.mcr"
                    | "74-fuzz-encoding-boms-utf32le-nobom.mcr"
            ) {
                continue;
            }
            let cmds = parse(path.to_str().unwrap())
                .unwrap_or_else(|e| panic!("{name} failed to parse: {e}"));
            assert!(!cmds.is_empty(), "{name} produced no commands");
        }
    }
}

/// The union of `command_name()`s across the corpus covers every command
/// type in the manifest checklist.
#[test]
fn corpus_covers_all_command_types() {
    let mut seen = HashSet::new();
    for entry in std::fs::read_dir(FIXTURE_DIR).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "mcr")
            && !matches!(
                path.file_name().unwrap().to_string_lossy().as_ref(),
                "16-malformed-edge.mcr"
                    | "21-edge-errors.mcr"
                    | "59-parse-error-edges.mcr"
                    | "70-fuzz-culture-ignorable.mcr"
                    | "71-fuzz-enumparse-events.mcr"
                    | "72-fuzz-image-payloads.mcr"
                    | "75-fuzz-int-forms.mcr"
                    | "76-fuzz-field-counts.mcr"
                    | "77-fuzz-coord-prefixes.mcr"
                    | "78-fuzz-separators.mcr"
                    | "80-fuzz-keywords.mcr"
                    | "81-fuzz-unknowns.mcr"
                    | "82-fuzz-huge.mcr"
                    | "83-fuzz-roundtrip.mcr"
                    | "74-fuzz-encoding-boms-utf16-nul-first.mcr"
                    | "74-fuzz-encoding-boms-utf32le-nobom.mcr"
            )
        {
            for n in names(&parse(path.to_str().unwrap()).unwrap()) {
                seen.insert(n);
            }
        }
    }
    for expected in [
        "DELAY",
        "MOUSE",
        "KEYBOARD",
        "TYPE TEXT",
        "TYPE DATE",
        "TYPE ENVIRONMENT",
        "SET CLIPBOARD",
        "IF CLIPBOARD EQUALS",
        "INCREMENT CLIPBOARD",
        "CLEAR CLIPBOARD",
        "PASTE",
        "WAIT FOR CURSOR",
        "MESSAGE BOX",
        "IF MESSAGE",
        "OPEN URL",
        "OPEN FILE",
        "IF FILE EXISTS",
        "DELETE FILE",
        "COPY FILE",
        "PLAY MACRO",
        "DIAL-UP/VPN",
        "SHUTDOWN",
        "WAIT FOR WINDOW",
        "WAIT FOR PROCESS",
        "WAIT FOR USER",
        "CLOSE WINDOW",
        "SWITCH TO WINDOW",
        "IF WINDOW EXISTS",
        "IF WINDOW IN FOCUS",
        "IF PROCESS EXISTS",
        "MOVE WINDOW",
        "REPEAT",
        "END REPEAT",
        "EXIT LOOP",
        "IF ITERATION EQUALS",
        "ELSE",
        "END IF",
        "BREAKPOINT",
        "PAUSE PLAYBACK",
        "LABEL",
        "COMMENT",
        "GOTO",
        "FIND PIXEL",
        "IF PIXEL FOUND",
        "IF PIXEL COLOR EQUALS",
        "FIND IMAGE",
        "IF IMAGE",
        "RUN CSHARP",
    ] {
        assert!(seen.contains(expected), "missing command type {expected}");
    }
}

/// `16-malformed-edge.mcr`: the first factory error is the bare `DELAY`
/// line (line 12) — `array[1]` missing.
#[test]
fn malformed_edge_aborts_at_first_bad_line() {
    let err = match parse(&format!("{FIXTURE_DIR}/16-malformed-edge.mcr")) {
        Err(e) => e,
        Ok(_) => panic!("expected parse error"),
    };
    assert_eq!(err.line, 12);
    assert_eq!(err.line_text, "DELAY");
}

/// `21-edge-errors.mcr`: the first factory error is the `FIND IMAGE`
/// line (line 2) — `Qk1G` is valid base64 but not a decodable image, and
/// the specified ctor has no try/catch so the whole file parse aborts.
#[test]
fn edge_errors_fixture_aborts_at_line_2() {
    let err = match parse(&format!("{FIXTURE_DIR}/21-edge-errors.mcr")) {
        Err(e) => e,
        Ok(_) => panic!("expected parse error"),
    };
    assert_eq!(err.line, 2);
    assert_eq!(err.line_text, "FIND IMAGE : Qk1G : 0");
}

/// `59-parse-error-edges.mcr`: the first factory error is line 1 —
/// `WAIT FOR USER : 88` lacks `array[2]` (modifier flags), indexed
/// outside any try/catch.
#[test]
fn parse_error_edges_fixture_aborts_at_line_1() {
    let err = match parse(&format!("{FIXTURE_DIR}/59-parse-error-edges.mcr")) {
        Err(e) => e,
        Ok(_) => panic!("expected parse error"),
    };
    assert_eq!(err.line, 1);
    assert_eq!(err.line_text, "WAIT FOR USER : 88");
}

/// Every line of `59-parse-error-edges.mcr` except the bare
/// blank-detail displayed rows (`SWITCH TO WINDOW`, the IF
/// WINDOW/PROCESS rows, `OPEN FILE`, `PLAY MACRO`, `TYPE TEXT`,
/// `RUN CSHARP` — all load at their empty defaults), the `0xFF`
/// hex-colour spelling (which loads as that colour) and the
/// trailing-blank-column `DELAY : 100 : :` independently produces
/// a `ParseError` via single-line
/// `parse_commands` — missing-field OOR
/// outside try blocks, `uint.Parse`/`int.Parse` failures, `R`/`C`/
/// double coordinate prefixes, `Math.Abs(int.MinValue)` overflow in
/// `WAIT FOR USER`, i32 delay overflow, trailing `" : :"`/`" ::"` strip
/// leftovers, and embedded `KeyCode` name misalignment.
#[test]
fn parse_error_edge_lines_all_error() {
    let text = std::fs::read_to_string(format!("{FIXTURE_DIR}/59-parse-error-edges.mcr")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 29);
    for line in lines {
        if matches!(
            line,
            "SWITCH TO WINDOW"
                | "IF WINDOW EXISTS"
                | "IF WINDOW IN FOCUS"
                | "IF PROCESS EXISTS"
                | "OPEN FILE"
                | "PLAY MACRO"
                | "TYPE TEXT"
                | "RUN CSHARP"
                | "IF PIXEL COLOR EQUALS : 1 : 2 : 0xFF : 0"
                | "DELAY : 100 : :"
        ) {
            assert_eq!(mcr::parse_commands(line).unwrap().len(), 1);
        } else {
            assert!(mcr::parse_commands(line).is_err(), "{line} should error");
        }
    }
}

/// `52-utf16le-no-bom.mcr` has no BOM: `File.OpenText` would decode it
/// as UTF-8 and open an EMPTY macro (every line unknown) — the
/// data-loss rescue in `decode_stream_reader` sniffs the UTF-16LE NUL
/// pattern instead, so the commands survive.
#[test]
fn utf16le_no_bom_parses_via_sniff() {
    let cmds = parse(&format!("{FIXTURE_DIR}/52-utf16le-no-bom.mcr")).unwrap();
    assert_eq!(names(&cmds), vec!["LABEL", "DELAY", "TYPE TEXT"]);
}

/// Encoding-matrix fixtures 49-51 + 53: UTF-16BE / UTF-32LE / UTF-32BE
/// BOMs decode through `read_text_csharp`'s `decode_stream_reader`
/// (UTF-32 sniffed before UTF-16 because `FF FE 00 00` prefixes the
/// UTF-16LE BOM); invalid UTF-8 bytes inside string payloads decode as
/// Windows-1252 (data-loss rescue) and still parse.
#[test]
fn encoding_matrix_fixtures_decode_and_parse() {
    for (name, expected) in [
        ("49-utf16be-bom.mcr", vec!["LABEL", "DELAY", "TYPE TEXT"]),
        ("50-utf32le-bom.mcr", vec!["LABEL", "DELAY", "TYPE TEXT"]),
        ("51-utf32be-bom.mcr", vec!["LABEL", "DELAY", "TYPE TEXT"]),
        (
            "53-invalid-utf8.mcr",
            vec!["LABEL", "TYPE TEXT", "MESSAGE BOX"],
        ),
    ] {
        let cmds = parse(&format!("{FIXTURE_DIR}/{name}")).unwrap();
        let got = names(&cmds);
        let got: Vec<&str> = got.iter().map(String::as_str).collect();
        assert_eq!(got, expected, "{name}");
    }
}

/// UTF-32 without a BOM (some editors' "Unicode (UTF-32)" save with the
/// BOM stripped) used to decode as NUL-riddled UTF-8 and open EMPTY —
/// the same data-loss trap the UTF-16 no-BOM sniff rescues. The quad
/// NUL pattern (three zero bytes per unit) is unambiguous for macro
/// text, so both endiannesses are rescued; ordinary UTF-8 whose length
/// happens to be a multiple of four must not be mis-sniffed.
#[test]
fn utf32_no_bom_decodes_via_sniff() {
    let text = "LABEL : start\r\n100 : DELAY\r\n";
    for little_endian in [true, false] {
        let bytes: Vec<u8> = text
            .chars()
            .flat_map(|c| {
                if little_endian {
                    (c as u32).to_le_bytes()
                } else {
                    (c as u32).to_be_bytes()
                }
            })
            .collect();
        let decoded = mcr::decode_csharp_bytes(&bytes);
        assert_eq!(decoded, text, "little_endian={little_endian}");
        let cmds = mcr::parse_commands(&decoded).unwrap();
        assert_eq!(names(&cmds), vec!["LABEL", "DELAY"]);
    }
    // Plain ASCII, length a multiple of four: untouched.
    assert_eq!(mcr::decode_csharp_bytes(b"LABEL : x\r\n"), "LABEL : x\r\n");
    // Binary quads without the text pattern: not rescued as UTF-32.
    let binary = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
    assert!(!mcr::decode_csharp_bytes(&binary).contains("LABEL"));
}

/// Opening a FIFO/device as a macro must fail fast with an error, not
/// block forever waiting for a writer (the GUI open path has no cancel
/// once the read starts).
#[cfg(unix)]
#[test]
fn read_text_csharp_rejects_fifo_without_blocking() {
    let dir = std::env::temp_dir().join(format!("omr-fifo-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("macro.mcr");
    let _ = std::fs::remove_file(&fifo);
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    let result = mcr::read_text_csharp(fifo.to_str().unwrap());
    let _ = std::fs::remove_file(&fifo);
    let err = result.expect_err("FIFO must be rejected, not read");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

/// Line-level outcomes for the malformed fixture, one line at a time via
/// `parse_commands` on single-line input.
#[test]
fn malformed_lines_behave_per_manifest() {
    // Unknown lines -> empty; keyword case/padding variants parse
    // to the canonical command instead of being silently dropped.
    for (line, want) in [
        ("BOGUS COMMAND : with fields", vec![]),
        ("UNKNOWNKEYWORD", vec![]),
        // scientific notation is not an int prefix -> unknown
        ("1e3 : DELAY", vec![]),
        ("mouse : 1 : 2 : Click : 0 : 0 : 0", vec!["MOUSE"]),
        ("MOUSE : 1 : 2 : Click : 0 : 0 : 0", vec!["MOUSE"]),
        (" Keyboard : A : KeyPress", vec!["KEYBOARD"]),
        ("ENDIF :", vec![]),
        ("ELSE :", vec![]),
        // delay prefix still emits DELAY
        ("100 : NOT A REAL COMMAND", vec!["DELAY"]),
    ] {
        let r = mcr::parse_commands(line).unwrap();
        assert_eq!(
            names(&r),
            want.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "{line}"
        );
    }

    // Bare DELAY still errors (its detail column is never blank);
    // bare LABEL/COMMENT/GOTO are blank-detail displayed rows and
    // load at their empty defaults.
    assert!(mcr::parse_commands("DELAY").is_err(), "DELAY should error");
    for line in ["LABEL", "COMMENT", "GOTO"] {
        assert_eq!(mcr::parse_commands(line).unwrap().len(), 1, "{line}");
    }

    // Factory-level int.Parse / missing-field errors.
    for line in [
        "Mouse : 1 : 2 : Wheel",
        "DELAY : abc",
        "DELAY : 500 : 0",
        "FIND PIXEL : 255 : 0 : 0 : 1 : 2 : 3",
        "IF PIXEL COLOR EQUALS : C10 : C20 : 255 : 0",
        "IF PIXEL COLOR EQUALS : 10 : 20 : notanumber : 0",
        "REPEAT : x : 0 : 0 :  : 0 : 0",
        "DELAY : 50 : 1",
        // `21-edge-errors.mcr` lines — image payload decode failures and
        // missing-field / coordinate-prefix `int.Parse` errors.
        "FIND IMAGE : Qk1G : 0",
        "IF IMAGE : Qk1G : 1",
        "Keyboard : SystemKeyUp",
        "Mouse : 10 : R20 : Click : 0 : 0 : 0",
        // `21-edge-errors.mcr` — prefix consumed, remainder `DELAY :`
        // strips to bare `DELAY` -> `array[1]` missing.
        "500 : DELAY :",
    ] {
        assert!(mcr::parse_commands(line).is_err(), "{line} should error");
    }

    // Manifest "valid" edge forms.
    for line in [
        "Mouse : 1 : 2 : BogusEvent : 0 : 0 : 0",
        "WAIT FOR USER : 88 : 3 : 0",
        "SET CLIPBOARD : text : 0",
    ] {
        let r = mcr::parse_commands(line).unwrap();
        assert_eq!(r.len(), 1, "{line}");
    }

    // Overflowing delay prefix is not a prefix -> whole line unknown.
    assert!(mcr::parse_commands("99999999999999999999 : DELAY")
        .unwrap()
        .is_empty());
}

/// Missing/short field tails: every line aborts the parse with
/// `array[N] out of range` (or a nested parse error) instead of
/// defaulting, matching the specified ctor indexing straight into `array[]`.
#[test]
fn short_field_lines_error() {
    for line in [
        // Unguarded array[2] (color + no rect).
        "IF PIXEL FOUND : 255",
        "FIND PIXEL : 255",
        // FIND PIXEL with a partial rect — 8 fields, missing array[7].
        "FIND PIXEL : 1 : 0 : 0 : 0 : 10 : 20",
        // MOVE WINDOW tails missing array[2]/[3]/[7].
        "MOVE WINDOW : Cap",
        "MOVE WINDOW : Cap : 0",
        "MOVE WINDOW : Cap : 0 : 0 : 1 : 2 : 3",
        // WAIT FOR needs at least title + appear flag (both are
        // displayed columns); WAIT FOR PROCESS shows the name
        // alone, so its name-only form loads and is absent here.
        "WAIT FOR : cap",
        // COPY FILE with a blank destination column loads (the
        // displayed row copied without its invisible trailing
        // separator), so it is absent here; a separator with
        // the source missing still errors.
        "COPY FILE :",
        // IF PIXEL COLOR EQUALS missing array[3] color.
        "IF PIXEL COLOR EQUALS : 10 : 20",
        // FIND IMAGE malformed L;T;W;H region (3 or empty fields).
        "FIND IMAGE : Qk1GAAAAAAAAADYAAAAoAAAAAgAAAAIAAAABABgAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAD/AAD/AAD/AAD/AAAAAA== : 0 : 0 : 1;2;3",
        "FIND IMAGE : Qk1GAAAAAAAAADYAAAAoAAAAAgAAAAIAAAABABgAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAD/AAD/AAD/AAD/AAAAAA== : 0 : 0 : 1;;3;4",
        // WAIT FOR USER needs the flag array before the pause ms.
        "WAIT FOR USER : 88",
        "WAIT FOR USER : x : y : yes : 0",
        // Mouse coordinate/event fields.
        "Mouse : R : 1 : Click",
        "Mouse : 1 : : Click",
        // LABEL/COMMENT separators with empty payload -> Substring OOB.
        "LABEL :",
        "COMMENT :",
        // `GOTO :` strips to bare `GOTO` -> array[1] missing.
        "GOTO :",
        // KeyCode name with no digits -> invalid key code.
        "Keyboard : KeyCode",
        "Keyboard : KeyCode ",
        // INCREMENT CLIPBOARD empty / non-numeric increment.
        "INCREMENT CLIPBOARD :",
        "INCREMENT CLIPBOARD : abc",
    ] {
        let err = match mcr::parse_commands(line) {
            Err(e) => e,
            Ok(_) => panic!("{line} should error"),
        };
        assert_eq!(err.line, 1, "{line}");
        assert_eq!(err.line_text, line, "{line}");
    }

    // Bare field-keywords whose detail column is never blank (no
    // ` : ` separator): each routes to a factory that immediately
    // indexes array[1]/array[2] -> ParseError. The blank-detail
    // displayed rows (TYPE TEXT, MESSAGE BOX, SET CLIPBOARD, the
    // caption/name commands, FIND/IF IMAGE, RUN CSHARP, OPEN/COPY
    // FILE, …) are absent: the bare name loads at empty defaults.
    for line in [
        "SHUTDOWN",
        "IF CLIPBOARD EQUALS",
        "IF ITERATION EQUALS",
        "IF PIXEL FOUND",
        "IF PIXEL COLOR EQUALS",
        "FIND PIXEL",
        "INCREMENT CLIPBOARD",
        "MOVE WINDOW",
        "WAIT FOR",
        "WAIT FOR USER",
        "REPEAT",
    ] {
        let err = match mcr::parse_commands(line) {
            Err(e) => e,
            Ok(_) => panic!("{line} should error"),
        };
        assert_eq!(err.line, 1, "{line}");
        assert_eq!(err.line_text, line, "{line}");
    }

    // Verified quirks that do NOT error (documented, not asserted as
    // failures): empty Y parses as 0, and increment 0 is valid.
    assert!(
        mcr::parse_commands("IF PIXEL COLOR EQUALS : R10 : : 255 : 0")
            .unwrap()
            .len()
            == 1
    );
    assert!(
        mcr::parse_commands("INCREMENT CLIPBOARD : 0")
            .unwrap()
            .len()
            == 1
    );
}

/// Field-level spot checks via `to_line()` round-trip.
#[test]
fn parsed_commands_serialize_back() {
    let cmds = mcr::parse_commands(
        "Mouse : R10 : C20 : Wheel : -2 : 1 : 5\n\
         DELAY : 250 : 1 : 100\n\
         REPEAT : 5 : 0 : 0 :  : 0 : 0\n\
         TYPE TEXT : a{#crlf#}b :: c\n",
    )
    .unwrap();
    assert_eq!(cmds.len(), 4);
    // X's `R` prefix wins the single coordinates_mode -> both axes `R`.
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "Mouse : R10 : R20 : Wheel : -2 : 1 : 5"
    );
    assert_eq!(cmds[1].lock().unwrap().to_line(), "DELAY : 250 : 1 : 100");
    assert_eq!(
        cmds[2].lock().unwrap().to_line(),
        "REPEAT : 5 : 0 : 0 :  : 0 : 0"
    );
    assert_eq!(
        cmds[3].lock().unwrap().to_line(),
        "TYPE TEXT : a{#crlf#}b :: c"
    );
}

/// `PLAY MACRO` keeps the inlining marker through the detailed parse.
#[test]
fn play_macro_marker_and_fixture_pair() {
    let parent = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/mcr/playmacro_parent.mcr"
    ))
    .unwrap();
    let detailed = mcr::parse_commands_detailed(&parent).unwrap();
    let pm = detailed
        .iter()
        .find(|p| p.play_macro_file.is_some())
        .expect("PLAY MACRO marker missing");
    assert_eq!(pm.play_macro_file.as_deref(), Some("playmacro_child.mcr"));
    assert_eq!(
        names(std::slice::from_ref(&pm.command)),
        vec!["PLAY MACRO".to_string()]
    );
}

// -- adversarial/edge-case parse fidelity (`ReadCommandsFromFile` quirks) --

/// `StreamReader.ReadLine` treats lone `\r` as a line terminator —
/// Rust `str::lines` does not. `DELAY : 1\rDELAY : 2` is TWO commands.
#[test]
fn lone_cr_splits_lines_like_readline() {
    let cmds = mcr::parse_commands("DELAY : 1\rDELAY : 2\r\nDELAY : 3\n").unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string(); 3]);
}

/// `File.OpenText` sniffs a UTF-16LE BOM and decodes accordingly.
#[test]
fn utf16le_bom_file_decodes() {
    let dir = std::env::temp_dir().join(format!("mcr-u16-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("u16.mcr");
    let mut bytes = vec![0xFF, 0xFE];
    for u in "DELAY : 7\nTYPE TEXT : hi\n".encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&path, &bytes).unwrap();
    let text = mcr::read_text_csharp(path.to_str().unwrap()).unwrap();
    assert_eq!(text, "DELAY : 7\nTYPE TEXT : hi\n");
    let cmds = mcr::parse_commands(&text).unwrap();
    assert_eq!(
        names(&cmds),
        vec!["DELAY".to_string(), "TYPE TEXT".to_string()]
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A legacy Windows-1252 byte (`é` = 0xE9, an ANSI-saved macro) decodes
/// to `é` instead of U+FFFD or failing the whole read like
/// `fs::read_to_string` — and survives a save/reload round-trip as UTF-8.
#[test]
fn invalid_utf8_is_cp1252_not_fatal() {
    let dir = std::env::temp_dir().join(format!("mcr-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.mcr");
    let mut bytes = b"DELAY : 7\nTYPE TEXT : a".to_vec();
    bytes.push(0xE9); // Latin-1 é — invalid UTF-8 standalone
    bytes.extend_from_slice(b"\nDELAY : 8\n");
    std::fs::write(&path, &bytes).unwrap();
    let text = mcr::read_text_csharp(path.to_str().unwrap()).unwrap();
    assert!(text.contains("a\u{e9}"), "{text:?}");
    let cmds = mcr::parse_commands(&text).unwrap();
    assert_eq!(names(&cmds).len(), 3);
    std::fs::remove_dir_all(&dir).ok();
}

/// `decode_csharp_bytes` is the in-memory twin of `read_text_csharp`
/// (compiled-runner payloads): BOM sniff + lossy fallback, never fails.
#[test]
fn decode_csharp_bytes_bom_variants() {
    // UTF-16LE BOM.
    let mut le = vec![0xFF, 0xFE];
    for u in "DELAY : 1".encode_utf16() {
        le.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(mcr::decode_csharp_bytes(&le), "DELAY : 1");

    // UTF-16BE BOM.
    let mut be = vec![0xFE, 0xFF];
    for u in "DELAY : 1".encode_utf16() {
        be.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(mcr::decode_csharp_bytes(&be), "DELAY : 1");

    // UTF-32LE BOM takes precedence over the UTF-16LE prefix.
    let mut u32le = vec![0xFF, 0xFE, 0x00, 0x00];
    for c in "DELAY : 1".chars() {
        u32le.extend_from_slice(&(c as u32).to_le_bytes());
    }
    assert_eq!(mcr::decode_csharp_bytes(&u32le), "DELAY : 1");

    // UTF-8 BOM stripped; bare UTF-8 passes through.
    assert_eq!(
        mcr::decode_csharp_bytes(&[0xEF, 0xBB, 0xBF, b'D', b'E', b'L']),
        "DEL"
    );
    assert_eq!(mcr::decode_csharp_bytes(b"DELAY : 1"), "DELAY : 1");
}

/// Invalid UTF-8 bytes decode as Windows-1252 instead of erroring or
/// U+FFFD — the compiled runner's `new StreamReader(stream)` never
/// fails either, and an ANSI-saved macro keeps its text.
#[test]
fn decode_csharp_bytes_invalid_utf8_is_cp1252() {
    let out = mcr::decode_csharp_bytes(&[b'D', b'E', 0xE9, b'L']);
    assert_eq!(out, "DE\u{e9}L");
    // Odd-length UTF-16 tail: the lone byte is dropped, not
    // decoded as a replacement char (see
    // `truncated_utf16_tail_drops_lone_byte`).
    let mut odd = vec![0xFF, 0xFE];
    odd.extend_from_slice(&[0x41, 0x00, 0x42]);
    assert_eq!(mcr::decode_csharp_bytes(&odd), "A");
}

/// Encoding-audit regressions: an ANSI/Windows-1252-saved macro keeps
/// its text (é, curly quotes, €) in every text command, a mostly-UTF-8
/// file with one legacy byte keeps BOTH, and UTF-16LE/BE without BOM
/// (incl. Vietnamese above U+00FF) opens with its commands instead of
/// empty. A plain UTF-8 file containing a NUL in a text field must NOT
/// be mis-sniffed as UTF-16.
#[test]
fn legacy_encodings_rescue_text_and_commands() {
    // cp1252: é=0xE9, “=0x93, ”=0x94, €=0x80.
    let mut ansi = b"TYPE TEXT : caf".to_vec();
    ansi.push(0xE9);
    ansi.extend_from_slice(b"\nMESSAGE BOX : ");
    ansi.push(0x93);
    ansi.extend_from_slice(b"hi");
    ansi.push(0x94);
    ansi.extend_from_slice(b"\nCOMMENT : 5");
    ansi.push(0x80);
    ansi.push(b'\n');
    let text = mcr::decode_csharp_bytes(&ansi);
    let cmds = mcr::parse_commands(&text).unwrap();
    let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
    assert_eq!(
        lines,
        vec![
            "TYPE TEXT : caf\u{e9}",
            "MESSAGE BOX : \u{201c}hi\u{201d}",
            "COMMENT : 5\u{20ac}",
        ]
    );
    // Save (UTF-8, no BOM) -> reload is identity.
    let saved = openrecorder_engine::mcr_write::serialize_commands(&cmds);
    assert!(!saved.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]));
    let reloaded = mcr::parse_commands(&mcr::decode_csharp_bytes(saved.as_bytes())).unwrap();
    let lines2: Vec<String> = reloaded
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect();
    assert_eq!(lines, lines2);

    // Mixed: valid UTF-8 Vietnamese + one legacy byte.
    let mut mixed = "TYPE TEXT : ti\u{1ebf}ng caf".as_bytes().to_vec();
    mixed.push(0xE9);
    mixed.push(b'\n');
    assert_eq!(
        mcr::decode_csharp_bytes(&mixed),
        "TYPE TEXT : ti\u{1ebf}ng caf\u{e9}\n"
    );

    // UTF-16LE/BE without BOM, Vietnamese + emoji, CRLF.
    let src = "DELAY : 7\r\nTYPE TEXT : ti\u{1ebf}ng Vi\u{1ec7}t \u{1f600}\r\nENDIF\r\n";
    for be in [false, true] {
        let mut bytes = Vec::new();
        for u in src.encode_utf16() {
            bytes.extend_from_slice(&if be { u.to_be_bytes() } else { u.to_le_bytes() });
        }
        assert_eq!(mcr::decode_csharp_bytes(&bytes), src, "be={be}");
        let cmds = mcr::parse_commands(&mcr::decode_csharp_bytes(&bytes)).unwrap();
        assert_eq!(
            names(&cmds),
            vec!["DELAY", "TYPE TEXT", "END IF"],
            "be={be}"
        );
    }
    // Single-line UTF-16LE without BOM or trailing newline.
    let mut bytes = Vec::new();
    for u in "ENDIF".encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(mcr::decode_csharp_bytes(&bytes), "ENDIF");

    // UTF-8 with a NUL inside a text field is not UTF-16.
    let cmds =
        mcr::parse_commands(&mcr::decode_csharp_bytes(b"TYPE TEXT : a\0b\nDELAY : 1\n")).unwrap();
    assert_eq!(names(&cmds), vec!["TYPE TEXT", "DELAY"]);
}

/// Known limit (see `read_text_csharp` docs): a macro saved without a
/// BOM in Shift-JIS, GBK or Windows-1258 is NOT sniffed — there is no
/// certain structural test (Shift-JIS pairs are also valid GBK and vice
/// versa; Windows-1258 differs from Windows-1252 in only 18 bytes), so
/// it falls into the UTF-8/Windows-1252 fallback. Pin that behaviour:
/// the ASCII command structure still parses, the non-ASCII text is
/// mojibake (byte pairs that happen to form valid UTF-8 decode as
/// such, the rest per-byte Windows-1252; no error, no U+FFFD), and
/// genuine UTF-8 /
/// Windows-1252 files are untouched by any future detector change
/// unless this test is updated deliberately.
#[test]
fn legacy_double_byte_encodings_decode_as_cp1252_mojibake() {
    // Shift-JIS for "TYPE TEXT : <konnichiha sekai>\n".
    let sjis: &[u8] = b"TYPE TEXT : \x82\xb1\x82\xf1\x82\xc9\x82\xbf\x82\xcd\x90\xa2\x8aE\n";
    // GBK for "TYPE TEXT : <ni hao shi jie zhong wen ce shi>\n".
    let gbk: &[u8] =
        b"TYPE TEXT : \xc4\xe3\xba\xc3\xca\xc0\xbd\xe7\xd6\xd0\xce\xc4\xb2\xe2\xca\xd4\n";
    // Windows-1258 for "TYPE TEXT : tieng Viet duoc\n" (combining tones).
    let cp1258: &[u8] = b"TYPE TEXT : ti\xea\xecng Vi\xea\xf2t \xf0\xfd\xf5\xf2c\n";
    let cases: [(&[u8], &str); 3] = [
        (
            sjis,
            // \xc9\x82 and \xcd\x90 are valid UTF-8 (U+0242, U+0350).
            "TYPE TEXT : \u{201a}\u{b1}\u{201a}\u{f1}\u{201a}\u{242}\u{bf}\
             \u{201a}\u{350}\u{a2}\u{160}E\n",
        ),
        (
            gbk,
            // \xc4\xb2 is valid UTF-8 (U+0132).
            "TYPE TEXT : \u{c4}\u{e3}\u{ba}\u{c3}\u{ca}\u{c0}\u{bd}\u{e7}\u{d6}\
             \u{d0}\u{ce}\u{132}\u{e2}\u{ca}\u{d4}\n",
        ),
        (
            cp1258,
            "TYPE TEXT : ti\u{ea}\u{ec}ng Vi\u{ea}\u{f2}t \u{f0}\u{fd}\u{f5}\u{f2}c\n",
        ),
    ];
    for (bytes, expected) in cases {
        let text = mcr::decode_csharp_bytes(bytes);
        assert_eq!(text, expected);
        assert!(!text.contains('\u{fffd}'));
        // Command structure is ASCII in every legacy codepage, so the
        // macro still opens with its commands; only the text is wrong.
        let cmds = mcr::parse_commands(&text).unwrap();
        assert_eq!(names(&cmds), vec!["TYPE TEXT"]);
    }
    // Guards a future detector must not break: valid UTF-8 CJK and
    // Windows-1252 Western text decode exactly as themselves.
    let utf8 = "TYPE TEXT : \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\n";
    assert_eq!(mcr::decode_csharp_bytes(utf8.as_bytes()), utf8);
    assert_eq!(
        mcr::decode_csharp_bytes(b"COMMENT : caf\xe9 r\xe9sum\xe9\n"),
        "COMMENT : caf\u{e9} r\u{e9}sum\u{e9}\n"
    );
}

/// No-BOM UTF-16/32 whose payload is mostly above U+00FF (CJK text)
/// defeats the NUL-pattern sniff — both bytes of most units are
/// non-zero — and used to open EMPTY, so a later Save baked the loss
/// over the only copy. The structural rescue (ASCII keyword start,
/// no NUL/replacement/control chars) must decode it in both
/// endiannesses, including a single line with no trailing newline,
/// while genuine UTF-8/Windows-1252 files (incl. one carrying a NUL
/// in a text field) are never reinterpreted.
#[test]
fn utf16_32_no_bom_cjk_payload_rescued_structurally() {
    let src = "TYPE TEXT : \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\u{4e16}\u{754c}\
               \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\u{4e16}\u{754c}\r\nDELAY : 5\r\n";
    let u16_bytes = |be: bool| -> Vec<u8> {
        src.encode_utf16()
            .flat_map(|u| if be { u.to_be_bytes() } else { u.to_le_bytes() })
            .collect()
    };
    let u32_bytes = |be: bool| -> Vec<u8> {
        src.chars()
            .flat_map(|c| {
                if be {
                    (c as u32).to_be_bytes()
                } else {
                    (c as u32).to_le_bytes()
                }
            })
            .collect()
    };
    for bytes in [
        u16_bytes(false),
        u16_bytes(true),
        u32_bytes(false),
        u32_bytes(true),
    ] {
        let text = mcr::decode_csharp_bytes(&bytes);
        assert_eq!(text, src);
        let cmds = mcr::parse_commands(&text).unwrap();
        assert_eq!(names(&cmds), vec!["TYPE TEXT", "DELAY"]);
    }
    // Single line, no trailing newline, CJK-heavy.
    let one = "TYPE TEXT : \u{4e2d}\u{6587}\u{4e2d}\u{6587}\u{4e2d}\u{6587}\u{4e2d}\u{6587}";
    let bytes: Vec<u8> = one.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    assert_eq!(mcr::decode_csharp_bytes(&bytes), one);
    // Bare keyword first, then CJK payload.
    let bare =
        "ENDIF\r\nCOMMENT : \u{4e2d}\u{6587}\u{6ce8}\u{91ca}\u{4e2d}\u{6587}\u{6ce8}\u{91ca}\r\n";
    let bytes: Vec<u8> = bare.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
    assert_eq!(mcr::decode_csharp_bytes(&bytes), bare);

    // Guards: genuine UTF-8 / Windows-1252 / NUL-carrying files are
    // not reinterpreted as UTF-16/32.
    let utf8 = "TYPE TEXT : \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\nDELAY : 5\n";
    assert_eq!(mcr::decode_csharp_bytes(utf8.as_bytes()), utf8);
    assert_eq!(
        mcr::decode_csharp_bytes(b"TYPE TEXT : caf\xe9 caf\xe9\nDELAY : 5\n"),
        "TYPE TEXT : caf\u{e9} caf\u{e9}\nDELAY : 5\n"
    );
    let cmds =
        mcr::parse_commands(&mcr::decode_csharp_bytes(b"TYPE TEXT : a\0b\nDELAY : 1\n")).unwrap();
    assert_eq!(names(&cmds), vec!["TYPE TEXT", "DELAY"]);
}

/// A hand-edited macro saved as UTF-16/32 without a BOM may start
/// with a comment/unknown line (`#`, `;`, non-ASCII text) before the
/// first command — the parser skips such lines in every other
/// encoding. The no-BOM sniff must not reject the whole file for
/// that first character: it opened EMPTY, and an edit + Save then
/// baked the loss over the only copy. Genuine UTF-8/Windows-1252
/// files starting the same way stay untouched.
#[test]
fn utf16_32_no_bom_leading_comment_line_rescued() {
    let u16_bytes = |src: &str, be: bool| -> Vec<u8> {
        src.encode_utf16()
            .flat_map(|u| if be { u.to_be_bytes() } else { u.to_le_bytes() })
            .collect()
    };
    let u32_bytes = |src: &str, be: bool| -> Vec<u8> {
        src.chars()
            .flat_map(|c| {
                if be {
                    (c as u32).to_be_bytes()
                } else {
                    (c as u32).to_le_bytes()
                }
            })
            .collect()
    };
    for src in [
        "# hand note\n; another\nDELAY : 5\nENDIF\n",
        "\u{1ebf} note\nDELAY : 5\nENDIF\n",
    ] {
        for bytes in [
            u16_bytes(src, false),
            u16_bytes(src, true),
            u32_bytes(src, false),
            u32_bytes(src, true),
        ] {
            let text = mcr::decode_csharp_bytes(&bytes);
            assert_eq!(text, src);
            let cmds = mcr::parse_commands(&text).unwrap();
            assert_eq!(names(&cmds), vec!["DELAY", "END IF"]);
        }
    }
    // CJK-heavy payload (structural rescue) behind a comment line.
    let src = "# x\nTYPE TEXT : \
               \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\u{4e16}\u{754c}\
               \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\u{4e16}\u{754c}\
               \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\u{4e16}\u{754c}\nDELAY : 5\n";
    for bytes in [u16_bytes(src, false), u16_bytes(src, true)] {
        assert_eq!(mcr::decode_csharp_bytes(&bytes), src);
    }
    // Guards: UTF-8 / Windows-1252 with the same leading comment.
    let utf8 = "# hand note\nDELAY : 5\nENDIF\n";
    assert_eq!(mcr::decode_csharp_bytes(utf8.as_bytes()), utf8);
    assert_eq!(
        mcr::decode_csharp_bytes(b"# caf\xe9\nDELAY : 5\n"),
        "# caf\u{e9}\nDELAY : 5\n"
    );
}

/// Repeated leading BOMs (editor prepending its BOM to a file that
/// already had one): keeping the extra U+FEFF silently dropped the
/// first command — and shifted a `LABEL` payload so its `GOTO` no
/// longer matched. All leading BOMs are stripped in every encoding.
#[test]
fn repeated_leading_boms_are_stripped() {
    // UTF-8 double/triple BOM.
    for boms in [2, 3] {
        let mut bytes = [0xEF, 0xBB, 0xBF].repeat(boms);
        bytes.extend_from_slice(b"LABEL : start\nGOTO : start\n");
        let text = mcr::decode_csharp_bytes(&bytes);
        assert_eq!(text, "LABEL : start\nGOTO : start\n");
        let cmds = mcr::parse_commands(&text).unwrap();
        let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
        assert_eq!(lines, vec!["LABEL : start", "GOTO : start"]);
    }
    // UTF-16LE/BE and UTF-32LE double BOM.
    let src = "DELAY : 5\nENDIF\n";
    let mut le16 = vec![0xFF, 0xFE, 0xFF, 0xFE];
    le16.extend(src.encode_utf16().flat_map(|u| u.to_le_bytes()));
    assert_eq!(mcr::decode_csharp_bytes(&le16), src);
    let mut be16 = vec![0xFE, 0xFF, 0xFE, 0xFF];
    be16.extend(src.encode_utf16().flat_map(|u| u.to_be_bytes()));
    assert_eq!(mcr::decode_csharp_bytes(&be16), src);
    let mut le32 = vec![0xFF, 0xFE, 0x00, 0x00, 0xFF, 0xFE, 0x00, 0x00];
    le32.extend(src.chars().flat_map(|c| (c as u32).to_le_bytes()));
    assert_eq!(mcr::decode_csharp_bytes(&le32), src);
}

/// A U+FEFF at the start of a mid-file line (concatenated files, an
/// editor inserting its BOM) used to silently drop that line's
/// command — or shift a `LABEL` payload so its `GOTO` no longer
/// matched. Line-start U+FEFFs are stripped at decode; a U+FEFF
/// inside a line is payload and is kept verbatim.
#[test]
fn mid_file_line_start_boms_are_stripped_payload_kept() {
    // LF, CRLF and lone-CR terminators, repeated BOMs, bare
    // keyword and delay-prefix lines.
    for src in [
        "DELAY : 5\n\u{FEFF}DELAY : 6\n",
        "DELAY : 5\r\n\u{FEFF}DELAY : 6\r\n",
        "DELAY : 5\r\u{FEFF}DELAY : 6\r",
        "DELAY : 5\n\u{FEFF}\u{FEFF}DELAY : 6\n",
    ] {
        let text = mcr::decode_csharp_bytes(src.as_bytes());
        assert!(!text.contains('\u{FEFF}'), "{src:?} -> {text:?}");
        let cmds = mcr::parse_commands(&text).unwrap();
        let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
        assert_eq!(lines, vec!["DELAY : 5", "DELAY : 6"], "{src:?}");
    }
    let text = mcr::decode_csharp_bytes(
        "GOTO : x\n\u{FEFF}LABEL : x\n\u{FEFF}ENDIF\n\u{FEFF}100 : DELAY : 6\n".as_bytes(),
    );
    let cmds = mcr::parse_commands(&text).unwrap();
    let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
    assert_eq!(
        lines,
        vec!["GOTO : x", "LABEL : x", "ENDIF", "DELAY : 100", "DELAY : 6"]
    );
    // Payload U+FEFF (not at line start) is kept verbatim.
    let src = "TYPE TEXT : \u{FEFF}hi\nCOMMENT : a\u{FEFF}b\n";
    let text = mcr::decode_csharp_bytes(src.as_bytes());
    assert_eq!(text, src);
    let cmds = mcr::parse_commands(&text).unwrap();
    let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
    assert_eq!(
        lines,
        vec!["TYPE TEXT : \u{FEFF}hi", "COMMENT : a\u{FEFF}b"]
    );
    // Only the exact line-start position is stripped: a U+FEFF
    // after leading spaces stays, and that line remains unknown.
    let text = mcr::decode_csharp_bytes("DELAY : 5\n \u{FEFF}DELAY : 6\n".as_bytes());
    assert_eq!(text, "DELAY : 5\n \u{FEFF}DELAY : 6\n");
    assert_eq!(mcr::parse_commands(&text).unwrap().len(), 1);
}

/// A truncated UTF-16 tail (one lone trailing byte) in a no-BOM
/// file used to reject the sniff entirely, so the whole macro
/// opened EMPTY; with a BOM the byte became U+FFFD glued to the
/// last line, aborting the load when that line ended in a numeric
/// field. The lone byte is now dropped and the sniff judges the
/// even prefix, so every complete command survives.
#[test]
fn truncated_utf16_tail_drops_lone_byte() {
    let src = "DELAY : 5\r\nDELAY : 6";
    for little_endian in [true, false] {
        let mut bytes: Vec<u8> = src
            .encode_utf16()
            .flat_map(|u| {
                if little_endian {
                    u.to_le_bytes()
                } else {
                    u.to_be_bytes()
                }
            })
            .collect();
        bytes.push(0x0D); // first byte of a truncated final unit
        let text = mcr::decode_csharp_bytes(&bytes);
        assert_eq!(text, src, "little_endian={little_endian}");
        let cmds = mcr::parse_commands(&text).unwrap();
        let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
        assert_eq!(lines, vec!["DELAY : 5", "DELAY : 6"]);
    }
    // Odd tail after a final CRLF, and the CJK-heavy structural
    // rescue path, both with no BOM.
    for src in [
        "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
        "TYPE TEXT : \u{4e2d}\u{6587}\u{4e2d}\u{6587}\u{4e2d}\u{6587}\r\nDELAY : 5",
    ] {
        let mut bytes: Vec<u8> = src.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        bytes.push(0x00);
        assert_eq!(mcr::decode_csharp_bytes(&bytes), src, "{src:?}");
    }
    // With a BOM the lone byte is dropped too (no U+FFFD breaking
    // the numeric field).
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(src.encode_utf16().flat_map(|u| u.to_le_bytes()));
    bytes.push(0x0D);
    assert_eq!(mcr::decode_csharp_bytes(&bytes), src);
    // Even-length truncation stays lossy by necessity: a lone
    // surrogate tail decodes to U+FFFD on its own unknown line
    // (complete commands before it survive), and a command cut
    // mid-line still aborts the strict parse rather than being
    // invented.
    let mut bytes: Vec<u8> = "DELAY : 5\r\n"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    bytes.extend_from_slice(&[0x3D, 0xD8]); // lone high surrogate
    let text = mcr::decode_csharp_bytes(&bytes);
    assert_eq!(text, "DELAY : 5\r\n\u{FFFD}");
    assert_eq!(mcr::parse_commands(&text).unwrap().len(), 1);
    let cut: Vec<u8> = "DELAY : 5\r\nDELAY :"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let text = mcr::decode_csharp_bytes(&cut);
    assert!(mcr::parse_commands(&text).is_err());
}

/// UTF-32 analogue of the truncated UTF-16 tail: a 1-3 byte
/// partial final unit in a no-BOM file used to reject the sniff
/// entirely (the macro opened EMPTY), and with a BOM the partial
/// unit became U+FFFD glued to the last line. The partial unit is
/// now dropped and the sniff judges the whole-unit prefix, so
/// every complete command survives in both endiannesses.
#[test]
fn truncated_utf32_tail_drops_partial_unit() {
    let src = "DELAY : 5\r\nDELAY : 6";
    let encode = |text: &str, little_endian: bool| -> Vec<u8> {
        text.chars()
            .flat_map(|c| {
                if little_endian {
                    (c as u32).to_le_bytes()
                } else {
                    (c as u32).to_be_bytes()
                }
            })
            .collect()
    };
    for little_endian in [true, false] {
        for tail in 1..=3usize {
            // No BOM: sniff must judge the whole-unit prefix.
            let mut bytes = encode(src, little_endian);
            bytes.extend_from_slice(&[0x0D, 0x00, 0x00][..tail]);
            let text = mcr::decode_csharp_bytes(&bytes);
            assert_eq!(text, src, "le={little_endian} tail={tail}");
            let cmds = mcr::parse_commands(&text).unwrap();
            let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
            assert_eq!(lines, vec!["DELAY : 5", "DELAY : 6"]);
            // With a BOM: no U+FFFD breaking the numeric field.
            let mut bytes = if little_endian {
                vec![0xFF, 0xFE, 0x00, 0x00]
            } else {
                vec![0x00, 0x00, 0xFE, 0xFF]
            };
            bytes.extend(encode(src, little_endian));
            bytes.extend_from_slice(&[0x0D, 0x00, 0x00][..tail]);
            assert_eq!(
                mcr::decode_csharp_bytes(&bytes),
                src,
                "bom le={little_endian}"
            );
        }
    }
    // Partial tail after a final CRLF, the CJK-heavy structural
    // rescue path, and a bare-keyword file near the sniff minimum,
    // all with no BOM.
    for src in [
        "DELAY : 5\r\nMouse : 1 : 2 : Click\r\n",
        "TYPE TEXT : \u{4e2d}\u{6587}\u{4e2d}\u{6587}\u{4e2d}\u{6587}\r\nDELAY : 5",
        "ENDIF",
    ] {
        for tail in 1..=3usize {
            let mut bytes = encode(src, true);
            bytes.extend_from_slice(&[0x00, 0x00, 0x00][..tail]);
            assert_eq!(mcr::decode_csharp_bytes(&bytes), src, "{src:?} tail={tail}");
        }
    }
    // Plain UTF-8 whose length is not a multiple of four, and
    // binary quads plus a tail, are not mis-sniffed as UTF-32.
    assert_eq!(
        mcr::decode_csharp_bytes(b"LABEL : x\r\nY"),
        "LABEL : x\r\nY"
    );
    let binary = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09];
    assert!(!mcr::decode_csharp_bytes(&binary).contains("LABEL"));
    // A complete but invalid unit (surrogate, above U+10FFFF)
    // stays lossy like a lone UTF-16 surrogate: U+FFFD on its own
    // unknown line, complete commands before it survive. A
    // command cut mid-line still aborts the strict parse.
    for bad in [0xD800u32, 0x0011_0000] {
        let mut bytes = encode("DELAY : 5\r\n", true);
        bytes.extend(bad.to_le_bytes());
        let text = mcr::decode_csharp_bytes(&bytes);
        assert_eq!(text, "DELAY : 5\r\n\u{FFFD}", "bad={bad:#x}");
        assert_eq!(mcr::parse_commands(&text).unwrap().len(), 1);
    }
    let cut = encode("DELAY : 5\r\nDELAY :", true);
    assert!(mcr::parse_commands(&mcr::decode_csharp_bytes(&cut)).is_err());
}

/// A truncated UTF-8 sequence at EOF is NOT dropped: each byte is
/// indistinguishable from a Windows-1252 legacy byte (a complete
/// legacy payload ending in e.g. `caf\xC3` = `cafÃ`), so the
/// legacy decode keeps it verbatim rather than eating payload.
/// Pinned so the UTF-16/32 tail rescue is not over-generalised.
#[test]
fn truncated_utf8_tail_stays_cp1252() {
    assert_eq!(
        mcr::decode_csharp_bytes(b"TYPE TEXT : caf\xc3"),
        "TYPE TEXT : caf\u{c3}"
    );
    assert_eq!(
        mcr::decode_csharp_bytes(b"TYPE TEXT : a\xe2\x82"),
        "TYPE TEXT : a\u{e2}\u{201a}"
    );
    // A partial UTF-8 BOM is likewise just legacy bytes.
    assert_eq!(
        mcr::decode_csharp_bytes(b"\xef\xbbDELAY : 5\n"),
        "\u{ef}\u{bb}DELAY : 5\n"
    );
}

/// Already-decoded text handed straight to a parser (clipboard,
/// import, concatenated files) used to keep a mid-file line-start
/// U+FEFF — only the byte-decode path stripped it — silently
/// dropping that line's command or shifting a `LABEL` payload.
/// Every public parse entry now strips line-start U+FEFFs;
/// payload U+FEFF inside a line is kept verbatim.
#[test]
fn parser_strips_line_start_boms_in_decoded_text() {
    let lines_of = |cmds: &[SharedCommand]| -> Vec<String> {
        cmds.iter().map(|c| c.lock().unwrap().to_line()).collect()
    };
    for src in [
        "\u{FEFF}DELAY : 5\n\u{FEFF}DELAY : 6\n",
        "DELAY : 5\r\n\u{FEFF}\u{FEFF}DELAY : 6\r\n",
        "DELAY : 5\r\u{FEFF}DELAY : 6\r",
        "GOTO : x\n\u{FEFF}LABEL : x\n\u{FEFF}ENDIF\n\u{FEFF}100 : DELAY : 6\n",
    ] {
        let cmds = mcr::parse_commands(src).unwrap();
        assert!(
            lines_of(&cmds).iter().all(|l| !l.contains('\u{FEFF}')),
            "{src:?}"
        );
        assert_eq!(mcr::parse_commands_detailed(src).unwrap().len(), cmds.len());
        assert_eq!(mcr::parse_commands_lossy(src).len(), cmds.len());
    }
    assert_eq!(
        lines_of(&mcr::parse_commands("GOTO : x\n\u{FEFF}LABEL : x\n").unwrap()),
        vec!["GOTO : x", "LABEL : x"]
    );
    // Multiline entry: segment-start U+FEFF stripped; a bare
    // keyword before `\r` parses (the `\r` is keyword padding).
    assert_eq!(
        lines_of(&mcr::parse_multiline("\u{FEFF}DELAY : 5\n\u{FEFF}ENDIF\n").unwrap()),
        vec!["DELAY : 5", "ENDIF"]
    );
    assert_eq!(
        mcr::parse_multiline("\u{FEFF}ENDIF\r\nENDIF\n")
            .unwrap()
            .len(),
        2
    );
    // Single-command entries.
    let one = mcr::parse_command_string_auto("\u{FEFF}DELAY : 6")
        .unwrap()
        .unwrap();
    assert_eq!(one.lock().unwrap().to_line(), "DELAY : 6");
    let one = mcr::parse_command_string_default("\u{FEFF}\u{FEFF}ENDIF")
        .unwrap()
        .unwrap();
    assert_eq!(one.command.lock().unwrap().to_line(), "ENDIF");
    // Payload U+FEFF kept; after leading spaces it is not at a
    // line start and that line remains unknown.
    let src = "TYPE TEXT : \u{FEFF}hi\nCOMMENT : a\u{FEFF}b\n \u{FEFF}DELAY : 6\n";
    assert_eq!(
        lines_of(&mcr::parse_commands(src).unwrap()),
        vec!["TYPE TEXT : \u{FEFF}hi", "COMMENT : a\u{FEFF}b"]
    );
    let one = mcr::parse_command_string_auto("\u{FEFF}TYPE TEXT : \u{FEFF}hi")
        .unwrap()
        .unwrap();
    assert_eq!(one.lock().unwrap().to_line(), "TYPE TEXT : \u{FEFF}hi");
}

/// The line-start strip must follow each entry point's own line
/// definition. `parse_multiline` splits on `\n` only, so a U+FEFF
/// after a lone `\r` is mid-segment payload, not a line start;
/// the single-command entries take one already-split line, so
/// only a leading U+FEFF is stripped. Eating those payload
/// U+FEFFs silently altered `COMMENT`/`TYPE TEXT` text.
#[test]
fn bom_strip_follows_each_entry_points_line_definition() {
    let lines_of = |cmds: &[SharedCommand]| -> Vec<String> {
        cmds.iter().map(|c| c.lock().unwrap().to_line()).collect()
    };
    // Multiline: segment starts (text start / after `\n`) strip,
    // including repeats; a U+FEFF after a lone `\r` inside a
    // segment is payload and stays verbatim.
    let cmds = mcr::parse_multiline(
        "\u{FEFF}COMMENT : a\r\u{FEFF}b\n\u{FEFF}\u{FEFF}ENDIF\nTYPE TEXT : c\r\u{FEFF}d\n",
    )
    .unwrap();
    assert_eq!(
        lines_of(&cmds),
        vec![
            "COMMENT : a\r\u{FEFF}b",
            "ENDIF",
            // `TYPE TEXT` serialization drops the lone `\r` (escape
            // rule) but must keep the payload U+FEFF after it.
            "TYPE TEXT : c\u{FEFF}d",
        ]
    );
    // Single-command entries: leading U+FEFFs strip, payload
    // U+FEFF after an embedded `\r`/`\n` stays verbatim.
    let one = mcr::parse_command_string_auto("\u{FEFF}\u{FEFF}COMMENT : a\r\u{FEFF}b")
        .unwrap()
        .unwrap();
    assert_eq!(one.lock().unwrap().to_line(), "COMMENT : a\r\u{FEFF}b");
    let one = mcr::parse_command_string_default("\u{FEFF}TYPE TEXT : a\r\u{FEFF}b")
        .unwrap()
        .unwrap();
    assert_eq!(
        one.command.lock().unwrap().to_line(),
        "TYPE TEXT : a\u{FEFF}b"
    );
    let one = mcr::parse_command_string_auto("COMMENT : a\n\u{FEFF}b")
        .unwrap()
        .unwrap();
    assert_eq!(one.lock().unwrap().to_line(), "COMMENT : a\n\u{FEFF}b");
}

/// Line-start U+FEFF before every construct kind (IF/ELSE/ENDIF
/// block, `COMMENT`, `LABEL`) is stripped consistently in the
/// whole-text entries, payload U+FEFF in a label name / comment
/// is kept, and serialization never adds a U+FEFF of its own:
/// serialize -> re-parse is stable.
#[test]
fn bom_before_if_comment_label_and_serialize_round_trip() {
    let lines_of = |cmds: &[SharedCommand]| -> Vec<String> {
        cmds.iter().map(|c| c.lock().unwrap().to_line()).collect()
    };
    let src = "\u{FEFF}IF FILE EXISTS : x.txt\n\
               \u{FEFF}COMMENT : \u{FEFF}hi\n\
               \u{FEFF}ELSE\n\
               \u{FEFF}LABEL : \u{FEFF}tag\n\
               \u{FEFF}ENDIF\n\
               GOTO : \u{FEFF}tag\n";
    let expected = vec![
        "IF FILE EXISTS : x.txt",
        "COMMENT : \u{FEFF}hi",
        "ELSE",
        "LABEL : \u{FEFF}tag",
        "ENDIF",
        "GOTO : \u{FEFF}tag",
    ];
    let cmds = mcr::parse_commands(src).unwrap();
    assert_eq!(lines_of(&cmds), expected);
    assert_eq!(
        mcr::parse_commands_detailed(src).unwrap().len(),
        expected.len()
    );
    assert_eq!(lines_of(&mcr::parse_commands_lossy(src)), expected);
    // Serialize: no U+FEFF is added at any line start, payload
    // U+FEFFs survive, and re-parsing the serialized text is
    // the identity.
    let serialized = lines_of(&cmds).join("\n") + "\n";
    assert!(!serialized.starts_with('\u{FEFF}'));
    assert!(!serialized.contains("\n\u{FEFF}"));
    let reparsed = mcr::parse_commands(&serialized).unwrap();
    assert_eq!(lines_of(&reparsed), expected);
}

/// `GetCodeByKey`: `IndexOf("KeyCode") > -1` → `int.Parse(Substring(7))`
/// throws on malformed input — the whole file parse aborts.
#[test]
fn keyboard_keycode_malformed_aborts() {
    assert!(mcr::parse_commands("Keyboard : KeyCodeX : KeyDown").is_err());
    assert!(mcr::parse_commands("Keyboard : xKeyCode9 : KeyDown").is_err());
    assert!(mcr::parse_commands("Keyboard : KeyCode99999999999 : KeyDown").is_err());
    // `int.Parse` tolerates surrounding whitespace after Substring(7).
    let ok = mcr::parse_commands("Keyboard : KeyCode 65 : KeyDown").unwrap();
    assert_eq!(names(&ok), vec!["KEYBOARD".to_string()]);
    // Unknown non-KeyCode names still fall back to the table (→ 0).
    let unk = mcr::parse_commands("Keyboard : NoSuchKey : KeyDown").unwrap();
    assert_eq!(names(&unk), vec!["KEYBOARD".to_string()]);
}

/// `FindImageCommand`/`IfImageCommand` ctors have no try/catch —
/// `Convert.FromBase64String`/`Image.FromStream` throw, aborting the load.
#[test]
fn image_commands_reject_bad_payloads() {
    assert!(mcr::parse_commands("FIND IMAGE : !!!not-base64!!! : 0").is_err());
    // Valid base64, not an image.
    assert!(mcr::parse_commands("FIND IMAGE : aGVsbG8gd29ybGQ= : 0").is_err());
    assert!(mcr::parse_commands("IF IMAGE : aGVsbG8gd29ybGQ= : 0 : 0 : 0 : 0").is_err());
}

// -- numeric boundaries & int.Parse/uint.Parse overflow --

/// `File.OpenText` strips the UTF-8 BOM; the decoded text carries no
/// U+FEFF into the parser or any serialized line.
#[test]
fn utf8_bom_file_decodes_without_feff() {
    let dir = std::env::temp_dir().join(format!("mcr-u8bom-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bom.mcr");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice("DELAY : 7\nTYPE TEXT : hi\n".as_bytes());
    std::fs::write(&path, &bytes).unwrap();
    let text = mcr::read_text_csharp(path.to_str().unwrap()).unwrap();
    assert!(!text.contains('\u{FEFF}'));
    let cmds = mcr::parse_commands(&text).unwrap();
    assert_eq!(
        names(&cmds),
        vec!["DELAY".to_string(), "TYPE TEXT".to_string()]
    );
    for c in &cmds {
        assert!(!c.lock().unwrap().to_line().contains('\u{FEFF}'));
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// `StreamReader.ReadLine` yields the final unterminated line — a missing
/// trailing newline does not drop the last command.
#[test]
fn missing_trailing_newline_still_parses_last_line() {
    let cmds = mcr::parse_commands("DELAY : 1\nENDIF").unwrap();
    assert_eq!(
        names(&cmds),
        vec!["DELAY".to_string(), "END IF".to_string()]
    );
}

/// A ~200KB single-line payload parses and round-trips (no line-length
/// limit in `ReadLine`/`Split`).
#[test]
fn long_type_text_line_parses_and_round_trips() {
    let payload = "a".repeat(200_000);
    let line = format!("TYPE TEXT : {payload}");
    let cmds = mcr::parse_commands(&line).unwrap();
    assert_eq!(names(&cmds), vec!["TYPE TEXT".to_string()]);
    assert_eq!(cmds[0].lock().unwrap().to_line(), line);
}

/// `int.Parse` accepts the full i32 range for `DELAY`;
/// i32 overflow is a `FormatException`/`OverflowException` -> ParseError.
#[test]
fn delay_i32_boundaries() {
    for (line, expected) in [
        ("DELAY : 2147483647", "DELAY : 2147483647"),
        ("DELAY : -2147483648", "DELAY : -2147483648"),
    ] {
        let cmds = mcr::parse_commands(line).unwrap();
        assert_eq!(names(&cmds), vec!["DELAY".to_string()], "{line}");
        assert_eq!(cmds[0].lock().unwrap().to_line(), expected, "{line}");
    }
    for line in ["DELAY : 2147483648", "DELAY : -2147483649"] {
        assert!(mcr::parse_commands(line).is_err(), "{line} should error");
    }
}

/// The `<int> : ` delay prefix uses `int.TryParse`: i32 extremes parse
/// (emitting `DELAY` before the consumed remainder), one past fails and the
/// whole line stays unknown.
#[test]
fn delay_prefix_i32_boundaries() {
    let cmds = mcr::parse_commands("2147483647 : DELAY").unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string()]);
    assert_eq!(cmds[0].lock().unwrap().to_line(), "DELAY : 2147483647");
    // `int.TryParse` fails on overflow -> no prefix -> unknown line.
    assert!(mcr::parse_commands("2147483648 : DELAY")
        .unwrap()
        .is_empty());
    assert!(mcr::parse_commands("-2147483649 : DELAY")
        .unwrap()
        .is_empty());
}

/// `WAIT FOR USER`: the timeout is i64-stored and abs'd at parse
/// time, so a finite value past i32 loads exactly instead of
/// aborting the whole file parse; a malformed spelling still does.
#[test]
fn wait_for_user_timeout_past_i32_loads_exactly() {
    let cmds = mcr::parse_commands("WAIT FOR USER : 88 : 3 : 0 : -2147483648\nDELAY : 1").unwrap();
    assert_eq!(
        names(&cmds),
        vec!["WAIT FOR USER".to_string(), "DELAY".to_string()]
    );
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "WAIT FOR USER : 88 : 3 : 0 : 2147483648"
    );
    assert!(mcr::parse_commands("WAIT FOR USER : 88 : 3 : 0 : 1.5").is_err());
}

/// `WAIT FOR`/`WAIT FOR PROCESS`: the ms/regex tail is read
/// sequentially in one guarded step — a malformed ms leaves the
/// defaults (ms=0, regex=false), but a finite timeout past i32 is
/// i64-stored and kept exact with its regex flag instead of
/// flipping to the wait-forever 0.
#[test]
fn wait_for_tail_timeout_past_i32_keeps_value_and_regex() {
    let cmds = mcr::parse_commands("WAIT FOR : t : appear : -2147483648 : 1").unwrap();
    assert_eq!(names(&cmds), vec!["WAIT FOR WINDOW".to_string()]);
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "WAIT FOR : t : appear : 2147483648 : 1"
    );

    let cmds = mcr::parse_commands("WAIT FOR PROCESS : p : appear : -2147483648 : 1").unwrap();
    assert_eq!(names(&cmds), vec!["WAIT FOR PROCESS".to_string()]);
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "WAIT FOR PROCESS : p : appear : 2147483648 : 1"
    );

    let cmds = mcr::parse_commands("WAIT FOR : t : appear : 1.5 : 1").unwrap();
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "WAIT FOR : t : appear : 0 : 0"
    );
}

/// `uint.Parse` boundaries: `FIND PIXEL`'s `Color` and
/// `IF PIXEL COLOR EQUALS`'s `Color` accept u32::MAX and reject u32::MAX+1
///.
#[test]
fn uint_color_boundaries() {
    let ok = mcr::parse_commands("FIND PIXEL : 4294967295 : 0").unwrap();
    assert_eq!(names(&ok), vec!["FIND PIXEL".to_string()]);
    assert!(mcr::parse_commands("FIND PIXEL : 4294967296 : 0").is_err());

    let ok = mcr::parse_commands("IF PIXEL COLOR EQUALS : 10 : 20 : 4294967295 : 0").unwrap();
    assert_eq!(names(&ok), vec!["IF PIXEL COLOR EQUALS".to_string()]);
    assert!(mcr::parse_commands("IF PIXEL COLOR EQUALS : 10 : 20 : 4294967296 : 0").is_err());
}

/// `Mouse` coords are `int.Parse` (i32 extremes OK); the event field goes
/// through `Enum.Parse`, so an in-i32-range number is `Other(v)` and an
/// out-of-range number throws `OverflowException` — uncaught, a parse
/// error.
#[test]
fn mouse_coord_and_event_boundaries() {
    let cmds = mcr::parse_commands("Mouse : 2147483647 : -2147483648 : Click : 0 : 0 : 0").unwrap();
    assert_eq!(names(&cmds), vec!["MOUSE".to_string()]);
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "Mouse : 2147483647 : -2147483648 : Click : 0 : 0 : 0"
    );

    // Numeric event name -> `Other(2147483647)`, serialized back as the
    // decimal discriminant like `Enum.ToString`.
    let cmds = mcr::parse_commands("Mouse : 1 : 2 : 2147483647").unwrap();
    assert_eq!(names(&cmds), vec!["MOUSE".to_string()]);
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "Mouse : 1 : 2 : 2147483647 : 0 : 0 : 0"
    );

    // One past i32::MAX -> OverflowException -> whole parse aborts.
    assert!(mcr::parse_commands("Mouse : 1 : 2 : 2147483648").is_err());
    // i32 coords themselves still bound-check.
    assert!(mcr::parse_commands("Mouse : 2147483648 : 0 : Click").is_err());
}

/// `48-prefix-sign-edge.mcr` + the `<int> : ` prefix sign/notation edges:
/// `int.TryParse` accepts `+`/`-` signs (`-0` == 0 → prefix consumed with
/// NO delay emitted) but rejects scientific notation (`1e3` → the whole
/// line stays unknown). `500 : DELAY :` is a ParseError — after the prefix
/// strip the remainder `DELAY :` hits the trailing-`" :"` strip inside
/// `command_from_string`, leaving bare `DELAY` with no `array[1]`.
#[test]
fn delay_prefix_sign_sci_and_trailing_colon() {
    assert!(mcr::parse_commands("1e3 : DELAY").unwrap().is_empty());

    let cmds = mcr::parse_commands("+5 : DELAY : 10").unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string(), "DELAY".to_string()]);
    assert_eq!(cmds[0].lock().unwrap().to_line(), "DELAY : 5");
    assert_eq!(cmds[1].lock().unwrap().to_line(), "DELAY : 10");

    let cmds = mcr::parse_commands("-0 : DELAY : 10").unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string()]);
    assert_eq!(cmds[0].lock().unwrap().to_line(), "DELAY : 10");

    assert!(mcr::parse_commands("500 : DELAY :").is_err());

    // The fixture itself: `1e3` yields nothing; the sign forms yield 3
    // DELAY commands total.
    let cmds = parse(&format!("{FIXTURE_DIR}/48-prefix-sign-edge.mcr")).unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string(); 3]);
    assert_eq!(
        cmds.iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect::<Vec<_>>(),
        vec![
            "DELAY : 5".to_string(),
            "DELAY : 10".to_string(),
            "DELAY : 10".to_string()
        ]
    );
}

/// `45-utf8-bom.mcr` / `46-utf16le-bom.mcr` / `47-lone-cr.mcr`: the
/// `read_text_csharp` (`File.OpenText`) path used by `parse()` decodes
/// all three encodings/line-ending styles into the same commands.
#[test]
fn encoding_fixtures_decode_and_parse() {
    for (name, expected) in [
        ("45-utf8-bom.mcr", vec!["LABEL", "DELAY"]),
        ("46-utf16le-bom.mcr", vec!["LABEL", "DELAY", "TYPE TEXT"]),
        ("47-lone-cr.mcr", vec!["LABEL", "DELAY", "COMMENT"]),
    ] {
        let cmds = parse(&format!("{FIXTURE_DIR}/{name}")).unwrap();
        assert_eq!(
            names(&cmds),
            expected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "{name}"
        );
    }
}

/// `int.Parse` accepts surrounding whitespace and a leading sign; `to_line`
/// re-serializes the canonical parsed value.
#[test]
fn int_parse_whitespace_and_sign_normalize() {
    let cmds = mcr::parse_commands("DELAY :  5").unwrap();
    assert_eq!(cmds[0].lock().unwrap().to_line(), "DELAY : 5");

    let cmds = mcr::parse_commands("DELAY : +7").unwrap();
    assert_eq!(cmds[0].lock().unwrap().to_line(), "DELAY : 7");

    let cmds = mcr::parse_commands("Mouse : +1 : +2 : Click").unwrap();
    assert_eq!(
        cmds[0].lock().unwrap().to_line(),
        "Mouse : 1 : 2 : Click : 0 : 0 : 0"
    );
}

/// NUL padding at a line boundary (fixed-buffer writer, clipboard
/// terminators appended to a saved file) used to silently drop
/// that line's command: a bare keyword no longer matched verbatim
/// (`ENDIF\0` at EOF, `\0DELAY : 5` at a line start) and a
/// `LABEL : x\0` no longer matched its `GOTO : x`. Boundary NUL
/// runs are now stripped at decode and at every parse entry,
/// while an interior NUL stays payload verbatim. A NUL after
/// leading spaces is not at a boundary and that line stays
/// unknown, exactly like a line-start U+FEFF after spaces.
#[test]
fn nul_padding_at_line_boundaries_rescued_interior_kept() {
    let lines_of = |cmds: &[SharedCommand]| -> Vec<String> {
        cmds.iter().map(|c| c.lock().unwrap().to_line()).collect()
    };
    for (bytes, expected) in [
        (
            &b"\0\0DELAY : 5\n\0ENDIF\0\nDELAY : 6\0\0"[..],
            vec!["DELAY : 5", "ENDIF", "DELAY : 6"],
        ),
        (
            b"DELAY : 5\r\n\0ENDIF\0\r\nDELAY : 6\0",
            vec!["DELAY : 5", "ENDIF", "DELAY : 6"],
        ),
        (
            b"DELAY : 5\r\0ENDIF\0\rDELAY : 6\0\0\0",
            vec!["DELAY : 5", "ENDIF", "DELAY : 6"],
        ),
        // NUL-only lines between commands, padding after the
        // final newline.
        (
            b"DELAY : 5\n\0\0\n\0\nDELAY : 6\n\0\0",
            vec!["DELAY : 5", "DELAY : 6"],
        ),
    ] {
        let text = mcr::decode_csharp_bytes(bytes);
        assert!(!text.contains('\0'), "{bytes:?} -> {text:?}");
        let cmds = mcr::parse_commands(&text).unwrap();
        assert_eq!(lines_of(&cmds), expected, "{bytes:?}");
    }
    // A padded label matches its goto again.
    let cmds =
        mcr::parse_commands(&mcr::decode_csharp_bytes(b"\0LABEL : x\0\nGOTO : x\0\n")).unwrap();
    assert_eq!(lines_of(&cmds), vec!["LABEL : x", "GOTO : x"]);
    // Interior NUL is payload and survives save/reload; a
    // trailing payload NUL is boundary padding and goes.
    let cmds = mcr::parse_commands(&mcr::decode_csharp_bytes(
        b"TYPE TEXT : a\0b\nCOMMENT : c\0d\nTYPE TEXT : hi\0\n",
    ))
    .unwrap();
    assert_eq!(
        lines_of(&cmds),
        vec!["TYPE TEXT : a\0b", "COMMENT : c\0d", "TYPE TEXT : hi"]
    );
    let saved = openrecorder_engine::mcr_write::serialize_commands(&cmds);
    let reloaded = mcr::parse_commands(&mcr::decode_csharp_bytes(saved.as_bytes())).unwrap();
    assert_eq!(lines_of(&reloaded), lines_of(&cmds));
    // Only the exact boundary position is stripped.
    let cmds = mcr::parse_commands("DELAY : 5\n \0DELAY : 6\n").unwrap();
    assert_eq!(lines_of(&cmds), vec!["DELAY : 5"]);
    // Already-decoded text at every parse entry.
    assert_eq!(
        lines_of(&mcr::parse_commands("\0ENDIF\0").unwrap()),
        vec!["ENDIF"]
    );
    assert_eq!(mcr::parse_commands_lossy("\0DELAY : 5\0\n").len(), 1);
    assert_eq!(
        lines_of(&mcr::parse_multiline("\0DELAY : 5\0\n\0ENDIF\0\n").unwrap()),
        vec!["DELAY : 5", "ENDIF"]
    );
    // Multiline/single-line: a NUL after a lone `\r` inside the
    // segment/line is interior payload, kept verbatim.
    assert_eq!(
        lines_of(&mcr::parse_multiline("COMMENT : a\r\0b\n").unwrap()),
        vec!["COMMENT : a\r\0b"]
    );
    let one = mcr::parse_command_string_auto("\0ENDIF\0")
        .unwrap()
        .unwrap();
    assert_eq!(one.lock().unwrap().to_line(), "ENDIF");
    let one = mcr::parse_command_string_auto("COMMENT : a\r\0b")
        .unwrap()
        .unwrap();
    assert_eq!(one.lock().unwrap().to_line(), "COMMENT : a\r\0b");
}

/// An empty file, a whitespace-only file, and a BOM-only file (in
/// every BOM encoding) all load as an empty macro — no error, no
/// phantom command — and serialize back to empty text. Exotic
/// whitespace (NBSP from a legacy byte, VT/FF) counts as blank.
#[test]
fn empty_whitespace_and_bom_only_files_load_empty() {
    let mut utf16le_bom_crlf = vec![0xFF, 0xFE];
    utf16le_bom_crlf.extend("\r\n".encode_utf16().flat_map(|u| u.to_le_bytes()));
    let cases: Vec<&[u8]> = vec![
        b"",
        b" \t\r\n \r \n",
        b"\x0b\x0c\n",
        b"\xa0\n", // legacy NBSP byte
        b"\xef\xbb\xbf",
        b"\xef\xbb\xbf \r\n",
        &[0xFF, 0xFE],
        &[0xFE, 0xFF],
        &[0xFF, 0xFE, 0x00, 0x00],
        &[0x00, 0x00, 0xFE, 0xFF],
        &utf16le_bom_crlf,
    ];
    for bytes in cases {
        let text = mcr::decode_csharp_bytes(bytes);
        let cmds = mcr::parse_commands(&text)
            .unwrap_or_else(|e| panic!("{bytes:?} should load empty: {e}"));
        assert!(cmds.is_empty(), "{bytes:?} -> {text:?}");
        assert_eq!(
            openrecorder_engine::mcr_write::serialize_commands(&cmds),
            ""
        );
    }
}

/// Encoding x line-ending combinations a hand-edited file
/// actually arrives in — UTF-16BE BOM + CRLF + no final newline,
/// UTF-16LE BOM + lone-CR endings, UTF-8 BOM with a legacy
/// Windows-1252 byte after it, CR-only legacy bytes with smart
/// quotes — all load with their text intact, and Save (UTF-8,
/// LF, no BOM) reloads to the identical commands.
#[test]
fn encoding_line_ending_matrix_save_reload_identity() {
    let lines_of = |cmds: &[SharedCommand]| -> Vec<String> {
        cmds.iter().map(|c| c.lock().unwrap().to_line()).collect()
    };
    let check = |bytes: &[u8], expected: Vec<&str>| {
        let text = mcr::decode_csharp_bytes(bytes);
        let cmds = mcr::parse_commands(&text).unwrap();
        assert_eq!(lines_of(&cmds), expected, "{bytes:?}");
        let saved = openrecorder_engine::mcr_write::serialize_commands(&cmds);
        assert!(!saved.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(!saved.contains('\r') && !saved.contains('\0'));
        let reloaded = mcr::parse_commands(&mcr::decode_csharp_bytes(saved.as_bytes())).unwrap();
        assert_eq!(lines_of(&reloaded), expected, "reload of {bytes:?}");
    };
    // UTF-16BE BOM, CRLF, no final newline.
    let src = "TYPE TEXT : caf\u{e9}\r\nMESSAGE BOX : \u{201c}hi\u{201d}\r\nENDIF";
    let mut bytes = vec![0xFE, 0xFF];
    bytes.extend(src.encode_utf16().flat_map(|u| u.to_be_bytes()));
    check(
        &bytes,
        vec![
            "TYPE TEXT : caf\u{e9}",
            "MESSAGE BOX : \u{201c}hi\u{201d}",
            "ENDIF",
        ],
    );
    // UTF-16LE BOM, lone-CR endings, no final terminator.
    let src = "DELAY : 5\rTYPE TEXT : hi\rENDIF";
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(src.encode_utf16().flat_map(|u| u.to_le_bytes()));
    check(&bytes, vec!["DELAY : 5", "TYPE TEXT : hi", "ENDIF"]);
    // UTF-8 BOM, then a legacy byte later in the file.
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"TYPE TEXT : caf\xe9\nDELAY : 5");
    check(&bytes, vec!["TYPE TEXT : caf\u{e9}", "DELAY : 5"]);
    // CR-only legacy bytes, smart quotes, no final terminator.
    check(
        b"TYPE TEXT : \x93hi\x94\rDELAY : 5\rENDIF",
        vec!["TYPE TEXT : \u{201c}hi\u{201d}", "DELAY : 5", "ENDIF"],
    );
    // Mixed endings in one file, error-free, last line kept.
    check(
        b"DELAY : 1\r\nDELAY : 2\rDELAY : 3\nDELAY : 4",
        vec!["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"],
    );
}

/// A corrupt (non-UTF-8) byte in a numeric field is a clear parse
/// error naming the physical line — across mixed CRLF/CR/LF
/// endings — never a silently dropped command or a panic. The
/// same byte in a text payload is rescued as Windows-1252, and
/// overlong/CESU-8 byte sequences in a payload neither panic nor
/// drop the following commands.
#[test]
fn corrupt_bytes_error_with_line_or_rescue_payload() {
    let text = mcr::decode_csharp_bytes(b"DELAY : 1\r\nDELAY : 2\rDELAY : \xe9\nDELAY : 4");
    let err = mcr::parse_commands(&text).err().unwrap();
    assert_eq!(err.line, 3);
    assert_eq!(err.line_text, "DELAY : \u{e9}");
    assert!(err.to_string().contains("line 3"), "{err}");

    // Invalid byte glued to a number at EOF (no trailing newline).
    let err = mcr::parse_commands(&mcr::decode_csharp_bytes(b"DELAY : 5\xe9"))
        .err()
        .unwrap();
    assert_eq!(err.line, 1);

    // Payload bytes rescue instead of erroring, following lines load.
    let cmds = mcr::parse_commands(&mcr::decode_csharp_bytes(
        b"TYPE TEXT : hi\xe9\nTYPE TEXT : a\xed\xa0\x80b\xc0\xafc\nDELAY : 5",
    ))
    .unwrap();
    let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
    assert_eq!(
        lines,
        vec![
            "TYPE TEXT : hi\u{e9}".to_string(),
            // CESU-8 surrogate + overlong '/' decode per byte as cp1252.
            "TYPE TEXT : a\u{ed}\u{a0}\u{20ac}b\u{c0}\u{af}c".to_string(),
            "DELAY : 5".to_string(),
        ]
    );
}

/// The exact Notepad save shapes — UTF-8 BOM + CRLF, with or
/// without the final CRLF — load identically to the LF original,
/// and every final-terminator spelling of a bare keyword
/// (none/LF/CR/CRLF/doubled) yields that one command.
#[test]
fn notepad_bom_crlf_loads_identically() {
    let lines_of = |bytes: &[u8]| -> Vec<String> {
        mcr::parse_commands(&mcr::decode_csharp_bytes(bytes))
            .unwrap()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect()
    };
    let expected = vec!["DELAY : 5".to_string(), "ENDIF".to_string()];
    assert_eq!(lines_of(b"DELAY : 5\nENDIF\n"), expected);
    assert_eq!(lines_of(b"\xef\xbb\xbfDELAY : 5\r\nENDIF\r\n"), expected);
    assert_eq!(lines_of(b"\xef\xbb\xbfDELAY : 5\r\nENDIF"), expected);
    // A BOM wedged between CR and LF is still line-boundary padding.
    assert_eq!(lines_of(b"DELAY : 5\r\xef\xbb\xbf\nENDIF\n"), expected);
    for bytes in [
        &b"ENDIF"[..],
        b"ENDIF\n",
        b"ENDIF\r",
        b"ENDIF\r\n",
        b"ENDIF\n\n",
        b"ENDIF\r\r\n",
    ] {
        assert_eq!(lines_of(bytes), vec!["ENDIF".to_string()], "{bytes:?}");
    }
}

/// Unicode whitespace-only lines (em space, ideographic space,
/// line separator) are blank like `Trim() == ""`, but U+2028/U+0085
/// are NOT `ReadLine` terminators: inside a payload they survive
/// verbatim, and glued into a numeric field they error on that
/// line instead of splitting the command in two.
#[test]
fn unicode_whitespace_blank_but_not_line_terminators() {
    for s in [
        "\u{2003}\n",
        "\u{3000}\r\n",
        "\u{2028}\n",
        "\u{feff}\u{2003}\r",
    ] {
        assert!(mcr::parse_commands(s).unwrap().is_empty(), "{s:?}");
    }
    let cmds = mcr::parse_commands("TYPE TEXT : a\u{2028}b\nDELAY : 6\n").unwrap();
    assert_eq!(cmds[0].lock().unwrap().to_line(), "TYPE TEXT : a\u{2028}b");
    let err = mcr::parse_commands("DELAY : 5\u{2028}DELAY : 6\n")
        .err()
        .unwrap();
    assert_eq!(err.line, 1);
}

/// Very long lines of each shape stay bounded and non-fatal: a
/// 1 MB whitespace-only line and a 1 MB unknown line are skipped
/// with the next command intact, a 1 MB digit field errors with a
/// bounded rendering naming its line, and millions of blank lines
/// before a command neither drop it nor shift its error line
/// number (the parse iterates lines lazily instead of collecting
/// a slice per physical line).
#[test]
fn very_long_and_blank_heavy_lines_stay_bounded() {
    let mut bytes = vec![b' '; 1_000_000];
    bytes.extend_from_slice(b"\r\nDELAY : 5");
    let cmds = mcr::parse_commands(&mcr::decode_csharp_bytes(&bytes)).unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string()]);

    let mut bytes = vec![b'z'; 1_000_000];
    bytes.extend_from_slice(b"\nDELAY : 5");
    let cmds = mcr::parse_commands(&mcr::decode_csharp_bytes(&bytes)).unwrap();
    assert_eq!(names(&cmds), vec!["DELAY".to_string()]);

    let mut text = String::from("DELAY : 1\nDELAY : ");
    text.push_str(&"9".repeat(1_000_000));
    let err = mcr::parse_commands(&text).err().unwrap();
    assert_eq!(err.line, 2);
    assert!(
        err.to_string().chars().count() < 500,
        "error rendering must stay bounded: {} chars",
        err.to_string().chars().count()
    );

    let mut text = "\n".repeat(2_000_000);
    text.push_str("DELAY : 5\r\nDELAY : \u{e9}");
    let err = mcr::parse_commands(&text).err().unwrap();
    assert_eq!(err.line, 2_000_002);

    let mut text = "\r\n".repeat(1_000_000);
    text.push_str("ENDIF");
    let cmds = mcr::parse_commands(&text).unwrap();
    assert_eq!(names(&cmds), vec!["END IF".to_string()]);
    assert!(mcr::parse_commands_lossy(&text).len() == 1);
}

/// Saving an empty macro writes a truly empty file (no BOM, no
/// newline), which reloads as an empty macro.
#[test]
fn empty_macro_saves_as_empty_file_and_reloads() {
    let dir = std::env::temp_dir().join(format!("mcr-empty-save-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("empty.mcr");
    openrecorder_engine::mcr_write::write_commands_to_file(&path, &[]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), Vec::<u8>::new());
    let text = mcr::read_text_csharp(path.to_str().unwrap()).unwrap();
    assert!(mcr::parse_commands(&text).unwrap().is_empty());
    std::fs::remove_dir_all(&dir).ok();
}

/// Comment/blank-line round-trip matrix: opening and re-saving a
/// macro must not drop, duplicate, reorder, or corrupt `COMMENT`
/// rows, nor turn one into an executable command (or vice versa).
/// The only lines that do not survive are the documented ones —
/// blank/whitespace-only lines and hand-written comment markers
/// (`#`, `//`, `;` — the format has no such syntax). Indented or
/// lowercase `comment` lines survive as canonical `COMMENT` rows.
/// Every case also asserts the second save is byte-identical to
/// the first, so normalization happens at most once.
#[test]
fn comment_and_blank_lines_round_trip_without_loss_or_duplication() {
    // (source, exact first save)
    let cases: &[(&str, &str)] = &[
        // Comment payloads are verbatim: trailing spaces/tabs,
        // leading spaces, empty and spaces-only payloads, and a
        // payload that itself contains the field separator.
        ("COMMENT : x   \n", "COMMENT : x   \n"),
        ("COMMENT : x\t\n", "COMMENT : x\t\n"),
        ("COMMENT :    x\n", "COMMENT :    x\n"),
        ("COMMENT : \n", "COMMENT : \n"),
        ("COMMENT :    \n", "COMMENT :    \n"),
        ("COMMENT : : :\n", "COMMENT : : :\n"),
        ("COMMENT : x :\n", "COMMENT : x :\n"),
        // Blank/whitespace-only lines between comments are the
        // documented drop; the comments keep their order and are
        // neither duplicated nor merged. NBSP/VT/FF lines are
        // whitespace-only; a ZWSP-only line is unknown, also
        // dropped; a BOM-only line is stripped to blank.
        (
            "COMMENT : a\n\n   \n\t\n\u{a0}\n\u{b}\n\u{c}\n\u{200b}\n\u{feff}\nCOMMENT : b\n",
            "COMMENT : a\nCOMMENT : b\n",
        ),
        // Hand-written comment markers are unknown lines: dropped
        // on save, never executed. Indented/lowercase comment
        // lines are comments: kept, canonicalized once.
        ("# hello\nDELAY : 5\n", "DELAY : 5\n"),
        ("// hello\nDELAY : 5\n", "DELAY : 5\n"),
        ("; hello\nDELAY : 5\n", "DELAY : 5\n"),
        (" COMMENT : x\nDELAY : 5\n", "COMMENT : x\nDELAY : 5\n"),
        ("\tCOMMENT : x\nDELAY : 5\n", "COMMENT : x\nDELAY : 5\n"),
        ("\u{a0}COMMENT : x\nDELAY : 5\n", "COMMENT : x\nDELAY : 5\n"),
        ("comment : x\n", "COMMENT : x\n"),
        // Line endings normalize to LF exactly once: CRLF, lone
        // CR, mixed endings, and a missing final newline all keep
        // every comment, in order, with payloads intact.
        (
            "COMMENT : a\r\n\r\nCOMMENT : b\r\n",
            "COMMENT : a\nCOMMENT : b\n",
        ),
        ("COMMENT : a\r\rCOMMENT : b\r", "COMMENT : a\nCOMMENT : b\n"),
        (
            "COMMENT : a\r\nCOMMENT : b\rCOMMENT : c\nCOMMENT : d",
            "COMMENT : a\nCOMMENT : b\nCOMMENT : c\nCOMMENT : d\n",
        ),
        ("COMMENT : a", "COMMENT : a\n"),
        // A BOM before the first comment (or on its own first
        // line) does not hide or shift the comment.
        ("\u{feff}COMMENT : a\n", "COMMENT : a\n"),
        ("\u{feff}\nCOMMENT : a\n", "COMMENT : a\n"),
        // Delay prefixes in front of a comment: non-positive
        // prefixes are consumed with no delay emitted, a positive
        // one becomes a real DELAY row before the comment, and
        // surrounding whitespace on the number is accepted. A
        // missing space before the colon is the hand-authored
        // separator spelling and loads the same; a doubled
        // space after it is keyword padding, comment kept.
        ("0 : COMMENT : x\n", "COMMENT : x\n"),
        ("-5 : COMMENT : x\n", "COMMENT : x\n"),
        (" 100 : COMMENT : x\n", "DELAY : 100\nCOMMENT : x\n"),
        ("\t100 : COMMENT : x\n", "DELAY : 100\nCOMMENT : x\n"),
        ("100: COMMENT : x\n", "DELAY : 100\nCOMMENT : x\n"),
        ("100 :  COMMENT : x\n", "DELAY : 100\nCOMMENT : x\n"),
        // Unicode line/paragraph separators inside a payload are
        // not line terminators and survive verbatim.
        ("COMMENT : a\u{2028}b\n", "COMMENT : a\u{2028}b\n"),
        ("COMMENT : a\u{85}b\n", "COMMENT : a\u{85}b\n"),
    ];
    for (src, expected) in cases {
        let cmds = mcr::parse_commands(src).unwrap();
        let saved = openrecorder_engine::mcr_write::serialize_commands(&cmds);
        assert_eq!(&saved, expected, "first save of {src:?}");
        let reloaded = mcr::parse_commands(&saved).unwrap();
        assert_eq!(
            openrecorder_engine::mcr_write::serialize_commands(&reloaded),
            saved,
            "second save of {src:?} must be identical"
        );
        assert_eq!(names(&reloaded), names(&cmds), "rows changed for {src:?}");
    }

    // A bare COMMENT after a delay prefix is the blank-detail
    // displayed row and loads empty; the short `COMMENT:x` form
    // is still the substring-out-of-range error, failing loudly
    // instead of silently dropping the comment (or the delay).
    assert_eq!(
        names(&mcr::parse_commands("100 : COMMENT\n").unwrap()),
        vec!["DELAY", "COMMENT"]
    );
    assert!(mcr::parse_commands("100 : COMMENT:x\n").is_err());

    // The delay-folding serializer folds a DELAY row into the
    // following COMMENT line, and that folded form reloads as
    // the same two rows (no duplicated or lost delay/comment).
    let cmds = mcr::parse_commands("DELAY : 100\nCOMMENT : x\n").unwrap();
    let folded = openrecorder_engine::mcr_write::serialize_commands_with_delay_prefixes(&cmds);
    assert_eq!(folded, "100 : COMMENT : x\n");
    let reloaded = mcr::parse_commands(&folded).unwrap();
    assert_eq!(names(&reloaded), vec!["DELAY", "COMMENT"]);
    assert_eq!(
        openrecorder_engine::mcr_write::serialize_commands(&reloaded),
        "DELAY : 100\nCOMMENT : x\n"
    );

    // Pasted CRLF text through the multiline entry point keeps
    // the raw segment's trailing CR in the comment payload (the
    // documented no-trim behaviour); saving and reloading as a
    // file then normalizes it away, with the comment itself
    // retained and no extra row appearing.
    let pasted = mcr::parse_multiline("COMMENT : a\r\n\r\nCOMMENT : b\r\n").unwrap();
    assert_eq!(names(&pasted), vec!["COMMENT", "COMMENT"]);
    let saved = openrecorder_engine::mcr_write::serialize_commands(&pasted);
    assert_eq!(saved, "COMMENT : a\r\nCOMMENT : b\r\n");
    let reloaded = mcr::parse_commands(&saved).unwrap();
    assert_eq!(
        openrecorder_engine::mcr_write::serialize_commands(&reloaded),
        "COMMENT : a\nCOMMENT : b\n"
    );
}
