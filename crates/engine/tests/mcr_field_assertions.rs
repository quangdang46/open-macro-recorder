//! Integration tests: explicit expected-field assertions for every
//! pixel / image / window-rect command in the screen fixtures
//! (`11-pixel-screen.mcr`, `12-image-screen.mcr`) plus the rect-bearing
//! lines in `17-kitchen-sink.mcr` and `20-edge-fields.mcr`.
//!
//! `SharedCommand` is a trait object with no downcast, so field-level
//! assertions go through the observable surface the rest of the suite
//! uses: `to_line()` (the canonical `ToString` re-serialization, which
//! emits EVERY parsed field), `describe()`, `kind()`, `screen_search()`
//! and `edit_dialog_fields()` (MOVE WINDOW exposes its stored state +
//! edge rect there). Field ORDER expectations are pinned against the
//! reference `ToString`s:
//!   the specification / the specification:
//!     `... : <T> : <L> : <B> : <R>`  (top,left,bottom,right — NOT L:T:W:H)
//!   the specification / the specification region:
//!     `... : <L>;<T>;<W>;<H>`       (left,top,width,height)
//!   the specification adds a `NOTFound` flag before the region that
//!   FindImageCommand does NOT have.
//!   the specification:
//!     `MOVE WINDOW : <caption> : <regex> : <StateCode> : <L> : <T> :
//!      <W> : <H>` — rect is L:T:W:H edges, StateCode is the FILE code
//!     (the stored `state` is the swapped value; see `state_code()`).
//!   the specification X-prefix quirk: `R` on X strips Y's first
//!   char blindly (`R10 : 20` -> y=0), and `R` on Y alone is a parse error.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use openrecorder_engine::command::{EditDialogFields, SharedCommand};
use openrecorder_engine::mcr;
use openrecorder_engine::primitives::{HotkeyModifiers, Rect};
use openrecorder_engine::{decode_base64_image, get_bitmap_as_base64, CommandKind};

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/mcr");

/// The 2x2 BMP payload shared by every FIND IMAGE / IF IMAGE fixture line.
const IMAGE_B64: &str = "Qk1GAAAAAAAAADYAAAAoAAAAAgAAAAIAAAABABgAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAD/AAD/AAD/AAD/AAAAAA==";

fn parse_fixture(name: &str) -> Vec<SharedCommand> {
    let text = std::fs::read_to_string(format!("{FIXTURE_DIR}/{name}")).unwrap();
    mcr::parse_commands(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn line(cmd: &SharedCommand) -> String {
    cmd.lock().unwrap().to_line()
}

fn kind(cmd: &SharedCommand) -> CommandKind {
    cmd.lock().unwrap().kind()
}

fn screen_search(cmd: &SharedCommand) -> bool {
    cmd.lock().unwrap().screen_search()
}

/// Index of the single command with `command_name() == name`.
fn index_of(cmds: &[SharedCommand], name: &str) -> usize {
    let found: Vec<usize> = cmds
        .iter()
        .enumerate()
        .filter(|(_, c)| c.lock().unwrap().command_name() == name)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(found.len(), 1, "expected exactly one {name}: {found:?}");
    found[0]
}

/// Canonical base64 the serializer emits for the fixture image payload —
/// `GetBitmapAsBase64` decodes then re-encodes as a 24bpp BMP, so the
/// emitted text is NOT guaranteed to equal the fixture string.
fn canonical_image_b64() -> String {
    let bytes = BASE64.decode(IMAGE_B64).unwrap();
    assert_eq!(bytes.len(), 70, "fixture BMP payload is 70 bytes");
    get_bitmap_as_base64(&bytes)
}

// ---------------------------------------------------------------------------
// 11-pixel-screen.mcr — 8 commands, all FIND PIXEL / IF PIXEL / IF PIXEL
// COLOR EQUALS.
// ---------------------------------------------------------------------------

#[test]
fn fixture_11_parses_eight_screen_commands() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("11-pixel-screen.mcr");
    assert_eq!(cmds.len(), 8);
    let names: Vec<&'static str> = cmds
        .iter()
        .map(|c| c.lock().unwrap().command_name())
        .collect();
    assert_eq!(
        names,
        [
            "FIND PIXEL",
            "FIND PIXEL",
            "FIND PIXEL",
            "IF PIXEL FOUND",
            "IF PIXEL FOUND",
            "IF PIXEL COLOR EQUALS",
            "IF PIXEL COLOR EQUALS",
            "IF PIXEL COLOR EQUALS",
        ]
    );
}

#[test]
fn fixture_11_find_pixel_zero_rect_and_flags() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("11-pixel-screen.mcr");

    // `FIND PIXEL : 255 : 0 : 0 : 0 : 0 : 0 : 0` — color 0x0000FF,
    // fgOnly=0, searchInRect=0, rect T:L:B:R all zero.
    let c = &cmds[0];
    assert_eq!(line(c), "FIND PIXEL : 255 : 0 : 0 : 0 : 0 : 0 : 0");
    assert_eq!(
        c.lock().unwrap().describe(),
        vec!["FIND PIXEL".to_string(), "0000FF".to_string()]
    );
    assert_eq!(kind(c), CommandKind::FindPixel);
    assert!(screen_search(c));

    // `FIND PIXEL : 16711680 : 1 : 0 : ...` — 0xFF0000, fgOnly=1.
    let c = &cmds[1];
    assert_eq!(line(c), "FIND PIXEL : 16711680 : 1 : 0 : 0 : 0 : 0 : 0");
    assert_eq!(
        c.lock().unwrap().describe()[1],
        "FF0000",
        "describe() renders color as %06X"
    );
}

#[test]
fn fixture_11_find_pixel_rect_is_top_left_bottom_right() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("11-pixel-screen.mcr");

    // `FIND PIXEL : 65280 : 0 : 1 : 100 : 200 : 300 : 400`
    // File order T:L:B:R -> stored Rect(left=200, top=100, right=400,
    // bottom=300): width 200, height 200. If the parser had read
    // L:T:W:H the serialized rect would differ; the round-trip line
    // pins T:L:B:R emission order.
    let c = &cmds[2];
    assert_eq!(
        line(c),
        "FIND PIXEL : 65280 : 0 : 1 : 100 : 200 : 300 : 400"
    );
    // 65280 = 0x00FF00.
    assert_eq!(c.lock().unwrap().describe()[1], "00FF00");
    assert_eq!(kind(c), CommandKind::FindPixel);
}

#[test]
fn fixture_11_if_pixel_found_rect_is_top_left_bottom_right() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("11-pixel-screen.mcr");

    // `IF PIXEL FOUND : 255 : 0 : 0 : 10 : 20 : 110 : 220`
    // T=10 L=20 B=110 R=220 -> Rect(20,10,220,110): width=200 height=100.
    // Negative check: right edge is the FOURTH rect field (220), bottom
    // the THIRD (110) — not left+width style values.
    let c = &cmds[3];
    assert_eq!(
        line(c),
        "IF PIXEL FOUND : 255 : 0 : 0 : 10 : 20 : 110 : 220"
    );
    assert_eq!(kind(c), CommandKind::If);
    // IfPixelFoundCommand deliberately has NO screen_search() override
    // (C# first-screen check omits it — see commands_if.rs:628).
    assert!(!screen_search(c));

    // `IF PIXEL FOUND : 0 : 1 : 1 : 0 : 0 : 1920 : 1080`
    // color=0, fgOnly=1, searchInRect=1, T:L:B:R = 0:0:1920:1080 ->
    // Rect(left=0, top=0, right=1080, bottom=1920). The fixture's
    // "1920 : 1080" lands in the B:R slots verbatim — i.e. bottom=1920,
    // right=1080 (portrait rect); the parser does NOT swap them.
    let c = &cmds[4];
    assert_eq!(line(c), "IF PIXEL FOUND : 0 : 1 : 1 : 0 : 0 : 1920 : 1080");
    assert_eq!(c.lock().unwrap().describe()[1], "000000");
}

#[test]
fn fixture_11_if_pixel_color_equals_fields() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("11-pixel-screen.mcr");

    // `... : 100 : 200 : 255 : 0` — absolute coords, color 0x0000FF,
    // notEquals=0.
    let c = &cmds[5];
    assert_eq!(line(c), "IF PIXEL COLOR EQUALS : 100 : 200 : 255 : 0");
    assert_eq!(
        c.lock().unwrap().describe(),
        vec!["IF PIXEL COLOR".to_string(), "0000FF".to_string()]
    );
    assert_eq!(kind(c), CommandKind::If);
    assert!(screen_search(c));

    // `... : R100 : R200 : 16711680 : 1` — R-prefixed coords round-trip
    // with the prefix; color 0xFF0000; notEquals=1.
    let c = &cmds[6];
    assert_eq!(
        line(c),
        "IF PIXEL COLOR EQUALS : R100 : R200 : 16711680 : 1"
    );
    assert_eq!(c.lock().unwrap().describe()[1], "FF0000");

    // `... : -10 : -20 : 0 : 0` — negative coords parse; color 0.
    let c = &cmds[7];
    assert_eq!(line(c), "IF PIXEL COLOR EQUALS : -10 : -20 : 0 : 0");
    assert_eq!(c.lock().unwrap().describe()[1], "000000");
}

// ---------------------------------------------------------------------------
// 12-image-screen.mcr — 5 commands: FIND IMAGE x2, IF IMAGE x3.
// ---------------------------------------------------------------------------

#[test]
fn fixture_12_finds_and_ifs_image() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("12-image-screen.mcr");
    assert_eq!(cmds.len(), 5);
    let names: Vec<&'static str> = cmds
        .iter()
        .map(|c| c.lock().unwrap().command_name())
        .collect();
    assert_eq!(
        names,
        [
            "FIND IMAGE",
            "FIND IMAGE",
            "IF IMAGE",
            "IF IMAGE",
            "IF IMAGE"
        ]
    );
}

#[test]
fn fixture_12_image_payload_decodes_to_2x2_bmp() {
    openrecorder_engine::register_command_parsers();
    // Sanity on the fixture payload itself: 70-byte BMP -> 2x2 RGB24.
    let img = decode_base64_image(IMAGE_B64).expect("fixture image decodes");
    assert_eq!((img.width, img.height), (2, 2));
    assert_eq!(img.rgb24.len(), 2 * 2 * 3);
}

#[test]
fn fixture_12_find_image_fields() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("12-image-screen.mcr");
    let canonical = canonical_image_b64();

    // `FIND IMAGE : <b64> : 0 : 90 : 10;20;100;50`
    // fields: fgOnly=0, similarity=90, region L;T;W;H = 10;20;100;50 ->
    // Rect(left=10, top=20, right=110, bottom=70). The serializer
    // re-emits L;T;W;H computed from edges — identical text only if the
    // parse stored edges correctly (right=left+width=110, NOT the raw
    // 4th field 50; bottom=top+height=70, NOT 100).
    let expected = format!("FIND IMAGE : {canonical} : 0 : 90 : 10;20;100;50");
    assert_eq!(line(&cmds[0]), expected);
    assert_eq!(kind(&cmds[0]), CommandKind::FindImage);
    assert!(screen_search(&cmds[0]));

    // `FIND IMAGE : <b64> : 1 : 80 : ` — fgOnly=1, similarity=80, EMPTY
    // region field -> search_region=None -> serialized as empty string
    // (trailing " : " preserved).
    let expected = format!("FIND IMAGE : {canonical} : 1 : 80 : ");
    assert_eq!(line(&cmds[1]), expected);
}

#[test]
fn fixture_12_if_image_fields_include_not_found_flag() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("12-image-screen.mcr");
    let canonical = canonical_image_b64();

    // `IF IMAGE : <b64> : 0 : 90 : 0 : 0;0;800;600`
    // IF IMAGE field order:
    //   b64 : PositionMouseToImg : Similarity : NOTFound : L;T;W;H
    // -> posMouse=0, similarity=90, notFound=0, region 0;0;800;600.
    let expected = format!("IF IMAGE : {canonical} : 0 : 90 : 0 : 0;0;800;600");
    assert_eq!(line(&cmds[2]), expected);
    assert_eq!(kind(&cmds[2]), CommandKind::If);
    assert!(screen_search(&cmds[2]));

    // `IF IMAGE : <b64> : 1 : 85 : 1 : 50;50;200;200`
    // posMouse=1, similarity=85, notFound=1, region L=50 T=50 W=200 H=200
    // -> edges right=250 bottom=250 (serializer re-derives W/H, so the
    // line round-trips only if edges were stored as left+width).
    let expected = format!("IF IMAGE : {canonical} : 1 : 85 : 1 : 50;50;200;200");
    assert_eq!(line(&cmds[3]), expected);

    // `IF IMAGE : <b64> : 0 : 0 : 1 : ` — similarity defaults-path 0,
    // notFound=1, empty region -> None.
    let expected = format!("IF IMAGE : {canonical} : 0 : 0 : 1 : ");
    assert_eq!(line(&cmds[4]), expected);
}

#[test]
fn fixture_12_emitted_image_payload_matches_fixture_bytes() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("12-image-screen.mcr");
    // The serialized base64 field is the canonical re-encode of the
    // DECODED fixture bytes — proves image_bytes stored the payload,
    // not the raw string. Compare decoded RGB24 of emitted vs fixture.
    let fixture_img = decode_base64_image(IMAGE_B64).unwrap();
    for (i, cmd) in cmds.iter().enumerate() {
        let emitted = line(cmd);
        let b64_field = emitted.split(" : ").nth(1).unwrap();
        let emitted_img = decode_base64_image(b64_field)
            .unwrap_or_else(|| panic!("cmd {i} emitted undecodable image: {emitted}"));
        assert_eq!(
            (
                emitted_img.width,
                emitted_img.height,
                emitted_img.rgb24.len()
            ),
            (
                fixture_img.width,
                fixture_img.height,
                fixture_img.rgb24.len()
            ),
            "cmd {i} image payload mismatch"
        );
        assert_eq!(
            emitted_img.rgb24, fixture_img.rgb24,
            "cmd {i} pixel data differs from fixture payload"
        );
    }
}

// ---------------------------------------------------------------------------
// 17-kitchen-sink.mcr — IF PIXEL COLOR EQUALS (line 29),
// IF PIXEL FOUND (30), FIND PIXEL (31), MOVE WINDOW (32).
// ---------------------------------------------------------------------------

#[test]
fn kitchen_sink_pixel_and_move_window_fields() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("17-kitchen-sink.mcr");
    assert_eq!(cmds.len(), 52);

    // Line 29: `IF PIXEL COLOR EQUALS : 100 : 100 : 0 : 0`
    let i = index_of(&cmds, "IF PIXEL COLOR EQUALS");
    assert_eq!(line(&cmds[i]), "IF PIXEL COLOR EQUALS : 100 : 100 : 0 : 0");
    assert_eq!(kind(&cmds[i]), CommandKind::If);
    assert!(screen_search(&cmds[i]));

    // Line 30: `IF PIXEL FOUND : 255 : 0 : 1 : 0 : 0 : 100 : 100`
    // T:L:B:R = 0:0:100:100 -> Rect(0,0,100,100) — square, so the
    // T:L:B:R vs L:T:W:H ambiguity is invisible here; still pinned.
    let i = index_of(&cmds, "IF PIXEL FOUND");
    assert_eq!(
        line(&cmds[i]),
        "IF PIXEL FOUND : 255 : 0 : 1 : 0 : 0 : 100 : 100"
    );
    assert_eq!(kind(&cmds[i]), CommandKind::If);

    // Line 31: `FIND PIXEL : 255 : 0 : 1 : 50 : 50 : 200 : 200`
    // T=50 L=50 B=200 R=200 -> Rect(50,50,200,200): width=height=150.
    // Negative: right edge is 200 (raw 4th field), bottom 200 — a
    // L:T:W:H misread would give right=250.
    let i = index_of(&cmds, "FIND PIXEL");
    assert_eq!(
        line(&cmds[i]),
        "FIND PIXEL : 255 : 0 : 1 : 50 : 50 : 200 : 200"
    );
    assert_eq!(kind(&cmds[i]), CommandKind::FindPixel);
    assert!(screen_search(&cmds[i]));

    // Line 32: `MOVE WINDOW : Untitled - Notepad : 0 : 0 : 10 : 10
    //  : 800 : 600` — caption : regex=0 : StateCode=0 : L=10 : T=10 :
    //  W=800 : H=600 -> Rect edges (10,10,810,610).
    let i = index_of(&cmds, "MOVE WINDOW");
    assert_eq!(
        line(&cmds[i]),
        "MOVE WINDOW : Untitled - Notepad : 0 : 0 : 10 : 10 : 800 : 600"
    );
    let fields = cmds[i].lock().unwrap().edit_dialog_fields();
    match fields {
        Some(EditDialogFields::MoveWindow(f)) => {
            assert_eq!(f.window_caption, "Untitled - Notepad");
            assert!(!f.treat_as_regex);
            // File StateCode 0 -> stored state 0 (the 1<->2 swap only
            // affects codes 1/2).
            assert_eq!(f.state, 0);
            // Edges, not raw fields: right = L+W = 10+800 = 810,
            // bottom = T+H = 10+600 = 610.
            assert_eq!(
                f.rect,
                Rect::new(10, 10, 810, 610),
                "MOVE WINDOW rect must be L:T:W:H decoded to edges"
            );
            assert_eq!(f.rect.width(), 800);
            assert_eq!(f.rect.height(), 600);
        }
        other => panic!("expected MoveWindow dialog fields, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 20-edge-fields.mcr — IF PIXEL COLOR EQUALS R-prefix quirk (lines 12-13)
// and MOVE WINDOW with out-of-range StateCode (line 19).
// ---------------------------------------------------------------------------

#[test]
fn edge_fields_pixel_color_r_prefix_quirk() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("20-edge-fields.mcr");
    assert_eq!(cmds.len(), 25);

    // Locate the two IF PIXEL COLOR EQUALS commands by their serialized
    // text (positional indexing is brittle — line 5 of this fixture
    // yields TWO commands).
    let r_quirk = cmds
        .iter()
        .position(|c| line(c).starts_with("IF PIXEL COLOR EQUALS : R"))
        .expect("R-prefixed IF PIXEL COLOR EQUALS");
    let plain = cmds
        .iter()
        .position(|c| line(c) == "IF PIXEL COLOR EQUALS : 10 : 20 : 255 : 1")
        .expect("absolute IF PIXEL COLOR EQUALS");

    // Line 12: `IF PIXEL COLOR EQUALS : R10 : 20 : 255 : 0`
    // C# quirk: the R check is on X ONLY, and
    // Y loses its first char blindly -> "20" becomes "0". Stored:
    // relative=true, x=10, y=0. Serialized: `R10 : R0 : 255 : 0`.
    assert_eq!(
        line(&cmds[r_quirk]),
        "IF PIXEL COLOR EQUALS : R10 : R0 : 255 : 0",
        "R on X strips Y's first char: y=0, re-emitted with R prefix"
    );

    // Line 13: `IF PIXEL COLOR EQUALS : 10 : 20 : 255 : 1`
    // absolute coords, color 0x0000FF, notEquals=1.
    assert_eq!(
        line(&cmds[plain]),
        "IF PIXEL COLOR EQUALS : 10 : 20 : 255 : 1"
    );
}

#[test]
fn edge_fields_move_window_state_code_and_rect() {
    openrecorder_engine::register_command_parsers();
    let cmds = parse_fixture("20-edge-fields.mcr");

    // Line 19: `MOVE WINDOW : X : 0 : 9 : 0 : 0 : 100 : 100`
    // StateCode 9 is out of the 0/1/2 range -> set_state_code maps it
    // to stored state 0 (the `_ => 0` arm); to_line re-emits StateCode
    // 0, NOT 9.
    let i = index_of(&cmds, "MOVE WINDOW");
    assert_eq!(
        line(&cmds[i]),
        "MOVE WINDOW : X : 0 : 0 : 0 : 0 : 100 : 100"
    );
    let fields = cmds[i].lock().unwrap().edit_dialog_fields();
    match fields {
        Some(EditDialogFields::MoveWindow(f)) => {
            assert_eq!(f.window_caption, "X");
            assert!(!f.treat_as_regex);
            assert_eq!(f.state, 0, "StateCode 9 must clamp to stored state 0");
            assert_eq!(f.rect, Rect::new(0, 0, 100, 100));
        }
        other => panic!("expected MoveWindow dialog fields, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Field assertions — file/system commands (OPEN FILE, IF FILE EXISTS,
// DELETE/COPY FILE, RASCONNECT, SHUTDOWN), window/process IFs, INCREMENT
// CLIPBOARD, RUN CSHARP escapes, Keyboard `none`, WAIT FOR USER flags.
// Lines are parsed inline through the real `mcr::parse_commands` registry.
// ---------------------------------------------------------------------------

fn parse_inline(text: &str) -> Vec<SharedCommand> {
    openrecorder_engine::register_command_parsers();
    mcr::parse_commands(text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

#[test]
fn open_file_args_and_admin_flag() {
    let cmds = parse_inline("OPEN FILE : app.exe : -x : 1\nOPEN FILE : app.exe\n");
    assert_eq!(cmds.len(), 2);
    // Full form round-trips verbatim.
    assert_eq!(line(&cmds[0]), "OPEN FILE : app.exe : -x : 1");
    // Minimal form: missing args -> "", missing flag -> 0, and `to_line`
    // ALWAYS emits all three fields (trailing " :  : 0").
    assert_eq!(line(&cmds[1]), "OPEN FILE : app.exe :  : 0");
    let dlg = cmds[0].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::FileOpen(f)) => {
            assert_eq!(f.filename, "app.exe");
            assert_eq!(f.arguments, "-x");
            assert!(f.run_as_administrator);
        }
        other => panic!("expected FileOpen dialog fields, got {other:?}"),
    }
    let dlg = cmds[1].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::FileOpen(f)) => {
            assert_eq!(f.arguments, "");
            assert!(!f.run_as_administrator);
        }
        other => panic!("expected FileOpen dialog fields, got {other:?}"),
    }
}

#[test]
fn if_file_exists_wildcard_and_file_paths() {
    let cmds = parse_inline(
        "IF FILE EXISTS : C:\\x\\*.txt\n\
         IF FILE EXISTS : plain.txt\n\
         DELETE FILE : a :: b.txt\n\
         COPY FILE : a :: b.txt : c :: d.txt\n",
    );
    assert_eq!(cmds.len(), 4);
    // There is NO separate wildcard flag — `*`/`?` inside the filename
    // field IS the wildcard (evaluate() branches on them); the pattern
    // round-trips verbatim.
    assert_eq!(line(&cmds[0]), "IF FILE EXISTS : C:\\x\\*.txt");
    assert_eq!(line(&cmds[1]), "IF FILE EXISTS : plain.txt");
    let dlg = cmds[0].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::FilePath(f)) => {
            assert_eq!(f.filename, "C:\\x\\*.txt");
        }
        other => panic!("expected FilePath dialog fields, got {other:?}"),
    }
    // DELETE/COPY FILE store paths RAW — ` :: ` is NOT unescaped on
    // these commands (see 35-escapes-raw-fields.mcr), so the literal
    // `::` survives into the stored filename and back out unchanged.
    assert_eq!(line(&cmds[2]), "DELETE FILE : a :: b.txt");
    assert_eq!(line(&cmds[3]), "COPY FILE : a :: b.txt : c :: d.txt");
    let dlg = cmds[3].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::CopyFile(f)) => {
            assert_eq!(f.from_filename, "a :: b.txt");
            assert_eq!(f.to_filename, "c :: d.txt");
        }
        other => panic!("expected CopyFile dialog fields, got {other:?}"),
    }
}

#[test]
fn rasconnect_name_and_shutdown_raw_codes() {
    let cmds = parse_inline(
        "RASCONNECT : VPN :: Connection\n\
         SHUTDOWN : 1\n\
         SHUTDOWN : 0\n\
         SHUTDOWN : 99\n\
         SHUTDOWN : -3\n",
    );
    assert_eq!(cmds.len(), 5);
    // RASCONNECT is a RAW field — ` :: ` is stored literally (unlike the
    // window-title commands), so the name keeps `::` and to_line is
    // byte-identical (serialize-stable).
    assert_eq!(line(&cmds[0]), "RASCONNECT : VPN :: Connection");
    assert_eq!(cmds[0].lock().unwrap().command_name(), "DIAL-UP/VPN");
    assert_eq!(cmds[0].lock().unwrap().describe()[1], "VPN :: Connection");
    let dlg = cmds[0].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::Ras(f)) => {
            assert_eq!(f.connection_name, "VPN :: Connection");
        }
        other => panic!("expected Ras dialog fields, got {other:?}"),
    }
    // SHUTDOWN stores the raw int discriminant — in-range AND
    // out-of-range values round-trip verbatim (`to_line` writes the
    // number, never the enum name).
    for (i, expected) in [
        (1usize, "SHUTDOWN : 1"),
        (2, "SHUTDOWN : 0"),
        (3, "SHUTDOWN : 99"),
        (4, "SHUTDOWN : -3"),
    ] {
        assert_eq!(line(&cmds[i]), expected);
    }
    // describe() uses the specified enum-name-for-1..4 / number-otherwise rule.
    assert_eq!(cmds[1].lock().unwrap().describe()[1], "ShutDown");
    assert_eq!(cmds[2].lock().unwrap().describe()[1], "0");
    assert_eq!(cmds[3].lock().unwrap().describe()[1], "99");
    let dlg = cmds[3].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::Shutdown(f)) => assert_eq!(f.shut_type, 99),
        other => panic!("expected Shutdown dialog fields, got {other:?}"),
    }
}

#[test]
fn window_and_process_commands_regex_flags() {
    let cmds = parse_inline(
        "CLOSE WINDOW : a :: b : 1\n\
         SWITCH TO WINDOW : x : 0\n\
         IF WINDOW IN FOCUS : a :: b : 1\n\
         IF PROCESS EXISTS : p.* : 1\n",
    );
    assert_eq!(cmds.len(), 4);
    // ` :: ` unescapes to ` : ` on parse and `escape_caption` re-escapes
    // on serialize -> byte-identical round-trip; regex flag = field 2.
    assert_eq!(line(&cmds[0]), "CLOSE WINDOW : a :: b : 1");
    assert_eq!(line(&cmds[1]), "SWITCH TO WINDOW : x : 0");
    assert_eq!(line(&cmds[2]), "IF WINDOW IN FOCUS : a :: b : 1");
    for (i, want_regex) in [(0usize, true), (1, false), (2, true)] {
        let dlg = cmds[i].lock().unwrap().edit_dialog_fields();
        match dlg {
            Some(EditDialogFields::WindowCaption(f)) => {
                assert_eq!(f.treat_as_regex, want_regex, "cmd {i}");
                if i == 0 || i == 2 {
                    assert_eq!(f.window_caption, "a : b", "cmd {i}");
                }
            }
            other => panic!("cmd {i}: expected WindowCaption fields, got {other:?}"),
        }
    }
    // IF PROCESS EXISTS: regex flag parsed AND re-emitted by `to_line`
    // so it survives save->load.
    assert_eq!(line(&cmds[3]), "IF PROCESS EXISTS : p.* : 1");
    let dlg = cmds[3].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::ProcessName(f)) => {
            assert_eq!(f.process_name, "p.*");
            assert!(f.treat_as_regex, "flag parsed and serialized");
        }
        other => panic!("expected ProcessName dialog fields, got {other:?}"),
    }
}

#[test]
fn increment_clipboard_value() {
    let cmds = parse_inline("INCREMENT CLIPBOARD : -7\nINCREMENT CLIPBOARD : 0\n");
    assert_eq!(cmds.len(), 2);
    assert_eq!(line(&cmds[0]), "INCREMENT CLIPBOARD : -7");
    assert_eq!(line(&cmds[1]), "INCREMENT CLIPBOARD : 0");
    let dlg = cmds[0].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::IncrementClipboard(f)) => assert_eq!(f.value, -7),
        other => panic!("expected IncrementClipboard dialog fields, got {other:?}"),
    }
}

#[test]
fn run_csharp_preserves_colon_colon_literal() {
    // ` :: ` must survive literally inside C# code — only `{#crlf#}` is
    // unescaped on parse and only `\n`/`\r` are re-escaped on serialize.
    let cmds = parse_inline("RUN CSHARP : var x = a :: b{#crlf#}var y = 1\n");
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        line(&cmds[0]),
        "RUN CSHARP : var x = a :: b{#crlf#}var y = 1"
    );
    let dlg = cmds[0].lock().unwrap().edit_dialog_fields();
    match dlg {
        Some(EditDialogFields::RunCSharp(f)) => {
            assert_eq!(f.csharp_code, "var x = a :: b\r\nvar y = 1");
        }
        other => panic!("expected RunCSharp dialog fields, got {other:?}"),
    }
}

#[test]
fn keyboard_unknown_key_serializes_as_none() {
    // Unknown key names resolve to vk 0 via `GetCodeByKey`; `key_name_by_vk(0)`
    // emits the literal `none`, which re-parses back to 0. A lowercase
    // known name (`a`) resolves like the dialog lookup instead.
    let cmds = parse_inline("Keyboard : a : KeyPress\nKeyboard : Bogus : KeyDown\n");
    assert_eq!(cmds.len(), 2);
    assert_eq!(line(&cmds[0]), "Keyboard : A : KeyPress");
    assert_eq!(line(&cmds[1]), "Keyboard : none : KeyDown");
    // Round-trip: `none` parses to key_code 0 again -> stable.
    let again = parse_inline("Keyboard : none : KeyPress\n");
    assert_eq!(line(&again[0]), "Keyboard : none : KeyPress");
}

#[test]
fn wait_for_user_non_one_anything_parses_hotkey() {
    // `43-wait-for-user-flags.mcr` semantics: `yes`/`true`/empty/`0` are
    // all != "1", so `wait_for_anything` stays false and the key/modifier
    // fields ARE parsed (unlike the `1` anything form which skips them).
    let cmds = parse_fixture("43-wait-for-user-flags.mcr");
    assert_eq!(cmds.len(), 5);
    let fields = |i: usize| {
        let dlg = cmds[i].lock().unwrap().edit_dialog_fields();
        match dlg {
            Some(EditDialogFields::WaitForUser(f)) => f,
            other => panic!("cmd {i}: expected WaitForUser fields, got {other:?}"),
        }
    };

    // `... : yes : 500` and `... : true : 0` -> hotkey waits, vk 88 mods 3.
    for (i, ms) in [(0usize, 500i64), (1, 0)] {
        let f = fields(i);
        assert!(!f.wait_for_anything, "cmd {i}");
        assert_eq!(f.key, 88, "cmd {i}");
        assert_eq!(f.modifiers, HotkeyModifiers(3), "cmd {i}");
        assert_eq!(f.pause_in_milliseconds, ms, "cmd {i}");
        assert_eq!(
            line(&cmds[i]),
            format!("WAIT FOR USER : 88 : 3 : 0 : {ms}"),
            "cmd {i} serializes the PARSED flag (0), not `yes`/`true`"
        );
    }
    // Empty and `0` anything fields behave identically (ms -1 -> Abs -> 1).
    for (i, ms) in [(2usize, 100i64), (3, 1)] {
        let f = fields(i);
        assert!(!f.wait_for_anything, "cmd {i}");
        assert_eq!(f.key, 88, "cmd {i}");
        assert_eq!(f.pause_in_milliseconds, ms, "cmd {i}");
    }
    // `... : 1 : -1` -> anything wait; key/mods keep defaults (88/Alt+Ctrl
    // coincidentally identical), ms is Math.Abs'd at parse -> 1.
    let f = fields(4);
    assert!(f.wait_for_anything);
    assert_eq!(f.pause_in_milliseconds, 1);
    assert_eq!(line(&cmds[4]), "WAIT FOR USER : 88 : 3 : 1 : 1");
}
