//! Fidelity regression tests for the `.mcr` parser divergences found in
//! the audit — each test pins behaviour verified against the specified reference
//! (the specification
//! `CreateFromCommandString`, plus the per-command `ToString`s).

use openrecorder_engine::command::EditDialogFields;
use openrecorder_engine::mcr;
use openrecorder_engine::primitives::MouseEventCodes;

/// Parse a single command string; panics with the error on failure.
fn parse_one(line: &str) -> openrecorder_engine::command::SharedCommand {
    let detailed = mcr::parse_commands(line).unwrap_or_else(|e| panic!("`{line}`: {e}"));
    assert_eq!(
        detailed.len(),
        1,
        "`{line}` produced {} commands",
        detailed.len()
    );
    detailed.into_iter().next().unwrap()
}

fn to_line(cmd: &openrecorder_engine::command::SharedCommand) -> String {
    cmd.lock().unwrap().to_line()
}

// ---------- §4a SET CLIPBOARD full unescape ----------

/// `SetClipboardCommand` parse runs the SAME `Unescape` chain as
/// TYPE TEXT (`{#crlf#}` -> CRLF, then ` :: ` -> ` : `;
/// the specification) even though `ToString` writes `" : "` raw.
#[test]
fn set_clipboard_unescapes_colon_colon() {
    let cmd = parse_one("SET CLIPBOARD : multiline{#crlf#}clip :: text : 0 : note");
    let c = cmd.lock().unwrap();
    assert_eq!(c.describe()[1], "multiline\r\nclip : text");
    // Write side stays asymmetric: `" : "` is emitted raw (C# ToString).
    assert_eq!(
        c.to_line(),
        "SET CLIPBOARD : multiline{#crlf#}clip : text : 0 : note"
    );
}

// ---------- §4b WAIT FOR / WAIT FOR PROCESS optional tail ----------

/// C# wraps `array[3]`+`array[4]` in ONE try/catch — ANY tail failure
/// still yields the command with defaults (the specification,
/// 491-499). `Math.Abs` is stored at parse time.
#[test]
fn wait_for_missing_tail_uses_defaults() {
    for line in [
        "WAIT FOR : t : appear",
        "WAIT FOR : t : appear : abc : 1",
        "WAIT FOR PROCESS : p : disappear : notanumber",
    ] {
        let cmd = parse_one(line);
        assert_eq!(to_line(&cmd), {
            let expect = if line.starts_with("WAIT FOR :") {
                "WAIT FOR : t : appear : 0 : 0"
            } else {
                "WAIT FOR PROCESS : p : disappear : 0 : 0"
            };
            expect.to_string()
        });
    }
}

/// Sequential try semantics: a good `array[3]` survives a missing
/// `array[4]`; a negative ms is stored `Math.Abs`'d.
#[test]
fn wait_for_partial_tail_and_abs_ms() {
    // ms parses, regex field missing -> ms kept, regex=false.
    let cmd = parse_one("WAIT FOR : t : appear : 300");
    assert_eq!(to_line(&cmd), "WAIT FOR : t : appear : 300 : 0");
    // Negative ms -> stored positive; full tail still works.
    let cmd = parse_one("WAIT FOR PROCESS : p : appear : -5000 : 1");
    assert_eq!(to_line(&cmd), "WAIT FOR PROCESS : p : appear : 5000 : 1");
}

// ---------- §4c IF CLIPBOARD EQUALS optional tail ----------

/// C# reads `array[2]`/`array[3]` inside one try — missing/bad tail
/// still yields a command with defaults.
#[test]
fn if_clipboard_equals_optional_tail() {
    // No tail at all -> defaults (Equals, not-equals=false).
    let cmd = parse_one("IF CLIPBOARD EQUALS : x");
    assert_eq!(to_line(&cmd), "IF CLIPBOARD EQUALS : x : 0 : 0");
    // array[2] present, array[3] missing -> NOTEquals kept, rest default.
    let cmd = parse_one("IF CLIPBOARD EQUALS : x : 1");
    assert_eq!(to_line(&cmd), "IF CLIPBOARD EQUALS : x : 1 : 0");
    // Full tail -> discriminant compare type.
    let cmd = parse_one("IF CLIPBOARD EQUALS : x : 1 : 2");
    assert_eq!(to_line(&cmd), "IF CLIPBOARD EQUALS : x : 1 : 2");
}

// ---------- §4d REPEAT random flag guard ----------

/// C# guards `array.Length > 6` before reading `array[5]`/`array[6]`
/// — a 6-field line leaves random=false.
#[test]
fn repeat_six_field_line_ignores_trailing_one() {
    // `REPEAT : 5 : 0 : 0 : p : 1` has Length==6 -> array[5] never read.
    let cmd = parse_one("REPEAT : 5 : 0 : 0 : p : 1");
    assert_eq!(to_line(&cmd), "REPEAT : 5 : 0 : 0 : p : 0 : 0");
    // 7 fields -> random flag + upper limit parsed; the setter zeroes count.
    let cmd = parse_one("REPEAT : 5 : 0 : 0 : p : 1 : 9");
    assert_eq!(to_line(&cmd), "REPEAT : 0 : 0 : 0 : p : 1 : 9");
}

// ---------- §4e/§4f/§4h Mouse ----------

/// `WheelDelta` is read for `Wheel` (required) and `HorizontalWheel`
/// (kept when present, 0 when absent so older short lines load);
/// every other event ignores `array[4]` entirely and keeps 0.
#[test]
fn mouse_wheel_delta_for_wheel_events() {
    let cmd = parse_one("Mouse : 1 : 2 : HorizontalWheel");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : HorizontalWheel : 0 : 0 : 0");
    let cmd = parse_one("Mouse : 1 : 2 : HorizontalWheel : -3 : 0 : 0");
    assert_eq!(
        to_line(&cmd),
        "Mouse : 1 : 2 : HorizontalWheel : -3 : 0 : 0"
    );

    // Non-wheel event with a NON-NUMERIC delta field still parses.
    let cmd = parse_one("Mouse : 1 : 2 : Click : abc : 0 : 0");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : Click : 0 : 0 : 0");

    // Wheel still requires a numeric delta.
    assert!(mcr::parse_commands("Mouse : 1 : 2 : Wheel").is_err());
    let cmd = parse_one("Mouse : 1 : 2 : Wheel : -2 : 0 : 0");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : Wheel : -2 : 0 : 0");
}

/// C# reads the coordinate prefix from X only and blindly strips Y's
/// first char.
#[test]
fn mouse_coord_prefix_asymmetry() {
    // Y prefixed while X is not -> int.Parse("R20") error in C#.
    assert!(mcr::parse_commands("Mouse : 10 : R20 : Click").is_err());
    // X prefixed -> Y loses its first char unconditionally: "20" -> "0".
    let cmd = parse_one("Mouse : R10 : 20 : Click");
    assert_eq!(to_line(&cmd), "Mouse : R10 : R0 : Click : 0 : 0 : 0");
    // X prefixed, Y carries its own prefix char which is also stripped.
    let cmd = parse_one("Mouse : C10 : R20 : Move");
    assert_eq!(to_line(&cmd), "Mouse : C10 : C20 : Move : 0 : 0 : 0");
}

/// `GetMouseCodeByEventName` is `Enum.Parse` — numeric strings resolve to
/// discriminants (defined -> name on ToString; undefined -> raw number).
#[test]
fn mouse_event_numeric_enum_parse() {
    // 512 == Move -> serializes back as the name.
    let cmd = parse_one("Mouse : 1 : 2 : 512");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : Move : 0 : 0 : 0");
    // 522 == Wheel -> the delta field IS parsed for numeric Wheel too.
    let cmd = parse_one("Mouse : 1 : 2 : 522 : 3 : 0 : 0");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : Wheel : 3 : 0 : 0");
    // -1 == Click.
    let cmd = parse_one("Mouse : 1 : 2 : -1");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : Click : 0 : 0 : 0");
    // Undefined discriminant -> stored raw, serialized as the number.
    let cmd = parse_one("Mouse : 1 : 2 : 999");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : 999 : 0 : 0 : 0");
    // Unknown NAMES still fall back to LeftButtonDown (C# catch arm).
    let cmd = parse_one("Mouse : 1 : 2 : BogusEvent : 0 : 0 : 0");
    assert_eq!(to_line(&cmd), "Mouse : 1 : 2 : LeftButtonDown : 0 : 0 : 0");
}

/// `Enum.Parse` numeric overflow is `OverflowException`, not
/// `ArgumentException` — it propagates (no fallback).
#[test]
fn mouse_event_numeric_overflow_is_error() {
    assert!(mcr::parse_commands("Mouse : 1 : 2 : 99999999999").is_err());
}

/// `IF PIXEL COLOR EQUALS` shares the X-prefix quirk but has NO `C`
/// prefix and no per-coordinate independence.
#[test]
fn pixel_color_coord_prefix_asymmetry() {
    // R on X strips Y's first char blindly: "20" -> "0".
    let cmd = parse_one("IF PIXEL COLOR EQUALS : R10 : 20 : 255 : 0");
    assert_eq!(to_line(&cmd), "IF PIXEL COLOR EQUALS : R10 : R0 : 255 : 0");
    // R on Y only -> int.Parse error.
    assert!(mcr::parse_commands("IF PIXEL COLOR EQUALS : 10 : R20 : 255 : 0").is_err());
    // `C` is not a prefix here either (falls through to int.Parse).
    assert!(mcr::parse_commands("IF PIXEL COLOR EQUALS : C10 : 20 : 255 : 0").is_err());
}

// ---------- §4g WAIT FOR USER modifiers width ----------

/// C# stores the raw `int.Parse` modifiers — `300` is NOT truncated to a
/// u8. `PauseInMilliseconds` is `Math.Abs`'d at
/// parse and serialized positive.
#[test]
fn wait_for_user_modifiers_keep_full_int() {
    let cmd = parse_one("WAIT FOR USER : 88 : 300 : 0 : 5000");
    assert_eq!(to_line(&cmd), "WAIT FOR USER : 88 : 300 : 0 : 5000");
    let cmd = parse_one("WAIT FOR USER : 88 : 3 : 0 : -5000");
    assert_eq!(to_line(&cmd), "WAIT FOR USER : 88 : 3 : 0 : 5000");
}

// ---------- §4i parse_commands_lossy partial collection ----------

/// The lossy variant returns commands collected BEFORE the first error
/// (its documented contract) rather than an empty vec.
#[test]
fn parse_commands_lossy_keeps_prefix_commands() {
    let cmds = mcr::parse_commands_lossy("ENDIF\nDELAY : abc\nELSE\n");
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].lock().unwrap().command_name(), "END IF");
    // All-valid input still parses fully; all-invalid yields empty.
    assert_eq!(mcr::parse_commands_lossy("ENDIF\nELSE\n").len(), 2);
    assert!(mcr::parse_commands_lossy("DELAY : abc\n").is_empty());
}

// ---------- §4j base64 whitespace ----------

/// `Convert.FromBase64String` ignores whitespace — the strict decoder
/// must strip it first (FindImageCommand/IfImageCommand ctors).
#[test]
fn base64_payload_ignores_whitespace() {
    use openrecorder_engine::commands::misc::FindImageCommand;
    use openrecorder_engine::commands_if::IfImageCommand;
    // "QUJDRA==" is "ABCD"; embedded space/tab/newline must not matter.
    for spaced in ["QUJD RA==", "QUJD\tRA==", "QUJD\nRA==", " QUJDRA== "] {
        assert_eq!(
            IfImageCommand::from_base64(spaced).image_bytes.as_deref(),
            Some(b"ABCD".as_slice()),
            "{spaced:?}"
        );
        assert_eq!(
            FindImageCommand::from_base64(spaced).image_bytes.as_deref(),
            Some(b"ABCD".as_slice()),
            "{spaced:?}"
        );
    }
}

/// Sanity: the new `MouseEventCodes::Other` round-trips through
/// `mouse_event_code()`/dialog fields like a defined variant.
#[test]
fn mouse_other_event_surfaces_via_dialog_fields() {
    let cmd = parse_one("Mouse : 7 : 8 : 999 : 0 : 1 : 3");
    let c = cmd.lock().unwrap();
    match c.edit_dialog_fields() {
        Some(EditDialogFields::Mouse(f)) => {
            assert_eq!(f.mouse_event_code, MouseEventCodes::Other(999));
            assert_eq!(f.wheel_delta, 0);
            assert!(f.use_current_position_ignore_xy);
            assert_eq!(f.randomize_coordinates_by, 3);
        }
        other => panic!("expected Mouse dialog fields, got {other:?}"),
    }
}
