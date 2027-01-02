//! Dedicated `WAIT FOR` (WaitForWindowCommand) parse/serialize coverage
//! for the `84-wait-for-window-match.mcr` / `85-wait-for-window-modes.mcr`
//! fixtures — the thinnest canonical-command surface (audit T7). The
//! on-disk token is `WAIT FOR` (`CommandName` stays `"WAIT FOR WINDOW"`);
//! the on-disk tail is `<caption> : <appear|disappear> : <ms> : <regex>`
//! (reference `MacroCommand.CreateFromCommandString`, reference
//! the specification, and
//! `WaitForWindowCommand.ToString` `:44-48`).
//!
//! Reference quirks pinned here:
//! - The mode word is ASCII-case-insensitive (`Appear` loads as
//!   appear, like the dialog spelling); unknown words (`PRESENT` /
//!   `gone`) parse as `disappear`.
//! - The ms/regex tail is read sequentially in one guarded step: a
//!   bad/missing ms discards BOTH tail fields (ms=0 = wait forever,
//!   regex=false); a good ms survives a missing regex field. The
//!   timeout is i64-stored, so a finite value past i32 is kept exact
//!   (saturating past i64) instead of flipping to wait-forever.
//! - Captions use the symmetric ` :: ` <-> ` : ` escape only — `{#crlf#}`
//!   is NOT special in titles.
//! - Playback-time matching (`WinApi.WindowExists`): regex arm is
//!   `RegexOptions.IgnoreCase` (invalid pattern -> false); plain arm is
//!   `item.Trim() == caption.Trim()` (ordinal, case-SENSITIVE) OR the
//!   `Ext.Like` wildcard fallback (case-INsensitive). Ported as
//!   `command::window_exists_item_match`.

use openrecorder_engine::command::{build_window_exists_regex, window_exists_item_match};
use openrecorder_engine::mcr;
use openrecorder_engine::SharedCommand;

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/mcr");

fn fixture_text(name: &str) -> String {
    mcr::read_text_csharp(&format!("{FIXTURE_DIR}/{name}")).unwrap()
}

fn parse_fixture(name: &str) -> Vec<SharedCommand> {
    openrecorder_engine::register_command_parsers();
    mcr::parse_commands(&fixture_text(name)).unwrap()
}

/// `(command_name, to_line)` pairs — `to_line` is the canonical
/// re-serialization the corpus round-trip pins.
fn lines(cmds: &[SharedCommand]) -> Vec<(String, String)> {
    cmds.iter()
        .map(|c| {
            let c = c.lock().unwrap();
            (c.command_name().to_string(), c.to_line())
        })
        .collect()
}

fn wait_for_lines(cmds: &[SharedCommand]) -> Vec<String> {
    lines(cmds)
        .into_iter()
        .filter(|(n, _)| n == "WAIT FOR WINDOW")
        .map(|(_, l)| l)
        .collect()
}

/// `84-wait-for-window-match.mcr`: regex vs plain captions, `::` title
/// escapes, wildcard/plain-text titles, an invalid-regex caption (the
/// `new Regex` catch -> `WindowExists` false), a partial tail
/// (`WAIT FOR : MissingTail : appear` — no ms/regex fields -> ms=0,
/// regex=false, i.e. wait-forever-appear), and a `<int> : ` delay
/// prefix. 13 commands: COMMENT + 10 WAIT FOR + DELAY + WAIT FOR.
#[test]
fn wait_for_window_match_fixture_parses_and_serializes() {
    let cmds = parse_fixture("84-wait-for-window-match.mcr");
    assert_eq!(cmds.len(), 13, "{:?}", lines(&cmds));
    assert_eq!(
        wait_for_lines(&cmds),
        vec![
            "WAIT FOR : Notepad : appear : 0 : 0".to_string(),
            "WAIT FOR : Untitled - Notepad : appear : 250 : 0".to_string(),
            "WAIT FOR : .*notepad.* : appear : 250 : 1".to_string(),
            "WAIT FOR : ^calc\\.exe$ : disappear : 250 : 1".to_string(),
            "WAIT FOR : [A-Z].* - Document : appear : 250 : 1".to_string(),
            // ` :: ` unescapes to ` : ` on read and re-escapes on write.
            "WAIT FOR : My Doc :: Title : appear : 250 : 0".to_string(),
            "WAIT FOR : a :: b :: c : disappear : 250 : 0".to_string(),
            "WAIT FOR : *wild?card* : appear : 100 : 0".to_string(),
            "WAIT FOR : RegexThatNeverCompiles[ : disappear : 100 : 1".to_string(),
            // Partial tail: caption + appear flag only -> ms=0, regex=0.
            "WAIT FOR : MissingTail : appear : 0 : 0".to_string(),
            "WAIT FOR : Delayed Window : appear : 500 : 1".to_string(),
        ]
    );
    // The delay prefix folds into its own DelayCommand BEFORE the wait.
    assert_eq!(
        lines(&cmds)[11],
        ("DELAY".to_string(), "DELAY : 100".to_string())
    );
}

/// `85-wait-for-window-modes.mcr`: appear-vs-disappear modes and the
/// timeout parameter edges. `Appear` loads as appear (case-insensitive
/// mode word); `PRESENT`/`gone` are unknown -> `disappear`; `-250` is `Math.Abs`'d
/// to 250; partial tails keep the parsed ms / default the missing tail
/// to 0+false. 11 commands: COMMENT + 8 WAIT FOR + DELAY + WAIT FOR.
#[test]
fn wait_for_window_modes_fixture_parses_and_serializes() {
    let cmds = parse_fixture("85-wait-for-window-modes.mcr");
    assert_eq!(cmds.len(), 11, "{:?}", lines(&cmds));
    assert_eq!(
        wait_for_lines(&cmds),
        vec![
            "WAIT FOR : AlreadyGone : disappear : 0 : 0".to_string(),
            "WAIT FOR : NeverArrives : appear : 5000 : 0".to_string(),
            // Case-variant flag: `Appear` -> appear; unknown
            // `PRESENT`/`gone` -> disappear.
            "WAIT FOR : CaseFlagAppear : appear : 0 : 0".to_string(),
            "WAIT FOR : CaseFlagPresent : disappear : 250 : 0".to_string(),
            "WAIT FOR : zzz.* : disappear : 0 : 1".to_string(),
            // `Math.Abs(int.Parse)` — negative ms stored positive.
            "WAIT FOR : NegativeTimeout : appear : 250 : 0".to_string(),
            // `... : appear : 250` (no regex field): ms kept, regex=false.
            "WAIT FOR : PartialTail : appear : 250 : 0".to_string(),
            // `... : gone` — not "appear" -> disappear, tail defaults.
            "WAIT FOR : MissingDisappear : disappear : 0 : 0".to_string(),
            "WAIT FOR : PrefixedDisappear : disappear : 100 : 0".to_string(),
        ]
    );
    assert_eq!(
        lines(&cmds)[9],
        ("DELAY".to_string(), "DELAY : 50".to_string())
    );
}

/// The `WAIT FOR` tail's try-block semantics, pinned at the string level
/// (the `22-wait-window-timeouts.mcr` corpus lines cover the same ground;
/// here the assertions are explicit per-field so a `wait_tail` refactor
/// can't silently reorder the sequential assignments).
#[test]
fn wait_for_tail_sequential_try_semantics() {
    openrecorder_engine::register_command_parsers();
    // Bad ms -> BOTH tail fields discarded (ms=0, regex=false) even
    // though array[4] says "1".
    let cmds = mcr::parse_commands("WAIT FOR : t : appear : notanum : 1").unwrap();
    assert_eq!(wait_for_lines(&cmds), vec!["WAIT FOR : t : appear : 0 : 0"]);
    // Good ms + missing regex -> ms kept, regex=false.
    let cmds = mcr::parse_commands("WAIT FOR : t : appear : 5000").unwrap();
    assert_eq!(
        wait_for_lines(&cmds),
        vec!["WAIT FOR : t : appear : 5000 : 0"]
    );
    // Past i32 the i64-stored timeout is abs'd and kept, regex too:
    // it must not flip to the wait-forever 0.
    let cmds = mcr::parse_commands("WAIT FOR : t : appear : -2147483648 : 1").unwrap();
    assert_eq!(
        wait_for_lines(&cmds),
        vec!["WAIT FOR : t : appear : 2147483648 : 1"]
    );
    // Negative ms -> Math.Abs.
    let cmds = mcr::parse_commands("WAIT FOR : t : disappear : -42 : 1").unwrap();
    assert_eq!(
        wait_for_lines(&cmds),
        vec!["WAIT FOR : t : disappear : 42 : 1"]
    );
    // Extra trailing fields are ignored (C# reads fixed indices only).
    let cmds = mcr::parse_commands("WAIT FOR : t : appear : 0 : 0 : extra : tail").unwrap();
    assert_eq!(wait_for_lines(&cmds), vec!["WAIT FOR : t : appear : 0 : 0"]);
}

/// A caption ending in `" :"` at the default tail (appear, timeout 0,
/// regex off) loads from the sacrificial line ending the loader strips,
/// like every sibling caption command (`IF WINDOW EXISTS : Notepad : :`).
/// Writing the canonical tail after such a caption re-splits it on
/// reload — the caption loses its trailing colon and `appear` shifts
/// into the mode field as a non-`"appear"` value, silently flipping
/// the wait to disappear against a different window.
#[test]
fn wait_trailing_colon_caption_survives_save_at_default_tail() {
    openrecorder_engine::register_command_parsers();
    for line in [
        "WAIT FOR : Notepad : :",
        "WAIT FOR : a :: b : :",
        "WAIT FOR PROCESS : notepad : :",
    ] {
        let cmds = mcr::parse_commands(line).unwrap();
        assert_eq!(lines(&cmds)[0].1, line, "{line:?}");
        let reloaded = mcr::parse_commands(&lines(&cmds)[0].1).unwrap();
        assert_eq!(lines(&reloaded)[0].1, line, "{line:?}");
    }
    // The sacrificial form means the default tail: appear, 0, regex off.
    let cmds = mcr::parse_commands("WAIT FOR : Notepad : :").unwrap();
    assert_eq!(
        format!("{:?}", cmds[0].lock().unwrap().edit_dialog_fields()),
        format!(
            "{:?}",
            Some(
                openrecorder_engine::command::EditDialogFields::WaitForWindow(
                    openrecorder_engine::command::WaitForWindowDialogFields {
                        window_caption: "Notepad :".to_string(),
                        exists: true,
                        pause_in_milliseconds: 0,
                        treat_as_regex: false,
                    }
                )
            )
        )
    );
    // A merely truncated WAIT FOR line (no sacrificial ending) is
    // still an error, not a silent appear-forever wait. The
    // name-only WAIT FOR PROCESS form is its displayed row and
    // loads at the appear/0/regex-off defaults.
    assert!(mcr::parse_commands("WAIT FOR : Notepad").is_err());
    assert_eq!(
        lines(&mcr::parse_commands("WAIT FOR PROCESS : notepad").unwrap())[0].1,
        "WAIT FOR PROCESS : notepad : appear : 0 : 0"
    );
}

/// Reference `WinApi.WindowExists` matching semantics via the implemented
/// predicate `command::window_exists_item_match`:
/// - regex arm: `RegexOptions.IgnoreCase` — case-insensitive `IsMatch`.
/// - plain arm: `item.Trim() == caption.Trim()` is ORDINAL
///   (case-sensitive), but the `Ext.Like` fallback is case-insensitive,
///   so a case-different literal still matches through `Like`.
/// - invalid regex pattern -> `catch {}` -> treated as NO regex (the
///   port passes `None`, falling back to the plain `Like` arm — NOTE:
///   the specified returns `false` outright on regex-compile failure; see
///   `docs/internal design notes` if this diverges).
#[test]
fn window_exists_matching_case_sensitivity_per_spec() {
    let re = build_window_exists_regex("note.*").unwrap();
    // Regex: IgnoreCase — "My NOTEpad" matches `note.*`.
    assert!(window_exists_item_match("My NOTEpad", "note.*", Some(&re)));
    assert!(!window_exists_item_match("Other", "note.*", Some(&re)));

    // Plain: trim-equality is ordinal but Like is case-insensitive, so
    // `notepad` still matches caption `Notepad`.
    assert!(window_exists_item_match("notepad", "Notepad", None));
    assert!(window_exists_item_match("  Notepad  ", "Notepad", None));
    assert!(window_exists_item_match("Notepad", "  Notepad  ", None));
    // Wildcards through the plain arm.
    assert!(window_exists_item_match(
        "Untitled - Notepad",
        "*notepad*",
        None
    ));
    assert!(window_exists_item_match("axbxc", "a*b*c", None));
    // `?` matches exactly one UTF-16 unit (unanchored — `axbyc` itself
    // satisfies `a?b?c`: a-x-b-y-c).
    assert!(window_exists_item_match("axbxc", "a?b?c", None));
    assert!(window_exists_item_match("axbyc", "a?b?c", None));
    // Too-short text can't satisfy the 3-unit pattern.
    assert!(!window_exists_item_match("ac", "a?b?c", None));
    assert!(!window_exists_item_match("Other", "Notepad", None));
    // Trim applies to BOTH sides of the equality arm — a padded caption
    // still matches an unpadded title.
    assert!(window_exists_item_match("Notepad", "  Notepad  ", None));
    // The equality arm trims the CAPTION too, so `Notepad ` (trailing
    // space) still equals `Notepad` even though Like itself would not
    // match (unanchored glob needs the literal trailing space present).
    assert!(window_exists_item_match("Notepad", "Notepad ", None));
}
