//! Shared `Host.ProcessExists` name matching — implementation of
//! `IfProcessExistsCommand.FindProcessByName`: strip ONE trailing ".exe"
//! (case-insensitive), exact process-name match first
//! (case-insensitive), then a scan of all process names with a
//! case-sensitive regex or the `Ext.Like` wildcard. Used by both the
//! Windows and macOS backends so the three-stage algorithm can't drift
//! between platforms.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use crate::command::{fold_case_simple, like};
use crate::dotnet_regex::{compile_user_regex, fancy_is_match_warned, RegexWarningSink, UserRegex};
use crate::primitives::{culture_ends_with, utf16_units_prefix_len};

/// `FindProcessByName`'s `ToLower().EndsWith(".exe")` + `Substring` — ONE
/// trailing suffix, applied up front so the exact, regex AND wildcard
/// passes all see the stripped name.
///
/// `EndsWith` is culture-sensitive (CurrentCulture): collation-ignorable
/// chars inside the `".exe"` span are skipped, so `"foo.e\u{AD}xe"`
/// strips. `ToLower()` runs first, making the check effectively
/// case-insensitive (no char lowercases INTO `.exe`'s ASCII letters, so
/// the lowered copy is only used for the boolean). The strip itself is
/// the blind `Substring(0, Length - 4)` — the last FOUR UTF-16 units of
/// the specified name, not the matched span (an ignorable inside the
/// suffix survives the cut, e.g. `"ab\u{AD}.exe"` -> `"ab\u{AD}"`).
fn strip_exe_suffix(name: &str) -> Cow<'_, str> {
    if culture_ends_with(&name.to_lowercase(), ".exe") {
        let total_units: usize = name.chars().map(char::len_utf16).sum();
        let keep = utf16_units_prefix_len(name, total_units.saturating_sub(4));
        Cow::Borrowed(&name[..keep])
    } else {
        Cow::Borrowed(name)
    }
}

/// Whether this unsupported pattern's log line is still owed.
/// `process_name_matches` is called once per IF PROCESS EXISTS but
/// every 500 ms by WAIT FOR PROCESS — logging per call spammed
/// stderr for the whole wait (unbounded at timeout 0). Log each
/// distinct pattern once per process; the set is capped so a
/// macro generating endless distinct patterns can't grow it
/// without bound (past the cap, log every time as before).
fn unsupported_pattern_log_owed(pattern: &str) -> bool {
    static LOGGED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let logged = LOGGED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut logged = logged.lock().unwrap();
    if logged.contains(pattern) {
        false
    } else {
        if logged.len() < 128 {
            logged.insert(pattern.to_string());
        }
        true
    }
}

/// Warning text for an unevaluatable process-name pattern, shared
/// by the stderr log and the GUI queue so both name the same cause.
/// Names the pattern, never the command: IF PROCESS EXISTS and
/// WAIT FOR PROCESS share the dedup key, and the gate identity is
/// key + message, so a command name here would warn twice for one
/// pattern (and misname the WAIT case).
pub(crate) fn unsupported_process_pattern_warning(pattern: &str, what: &str) -> String {
    format!(
        "Process name pattern {pattern:?} uses .NET-only regex syntax ({what}); \
         treating as no match (internal notes AC20)"
    )
}

/// Dedup key for the GUI queue: one warning per distinct pattern,
/// so a second bad pattern is not suppressed by the first.
pub(crate) fn unsupported_process_pattern_key(pattern: &str) -> String {
    format!("unmatchable-process-regex:{pattern}")
}

fn log_unsupported_process_pattern(pattern: &str, what: &str) {
    if unsupported_pattern_log_owed(pattern) {
        // The pattern is Debug-quoted inside the warning, but
        // that leaves bidi/zero-width chars verbatim and the
        // line unbounded; render like every warning surface.
        // (The GUI-sink path is bounded by the queue override.)
        crate::err_line!(
            "openrecorder: {}",
            crate::host::bounded_warning_line(&unsupported_process_pattern_warning(pattern, what))
        );
    }
}

/// Where a pattern warning goes: the stderr log (headless /
/// edit-dialog Test) or a caller-supplied sink that queues it for
/// the GUI (playback), receiving the dedup key and message. The
/// sink owns deduplication, like `queue_backend_warning`. Covers
/// both the unevaluatable-pattern warning and the step-limit
/// abort warning from the backtracking engines.
type UnsupportedPatternWarning<'a> = RegexWarningSink<'a>;

fn warn_unsupported_process_pattern(
    warn: UnsupportedPatternWarning<'_>,
    pattern: &str,
    what: &str,
) {
    match warn {
        Some(sink) => sink(
            &unsupported_process_pattern_key(pattern),
            unsupported_process_pattern_warning(pattern, what),
        ),
        None => log_unsupported_process_pattern(pattern, what),
    }
}

/// `Host.ProcessExists` core: exact match on the stripped name first, then
/// `Regex(stripped)` (case-sensitive, like the specified `new Regex(name)` — no
/// `RegexOptions`) or `Like(stripped)` over every process name.
/// `IfProcessExistsCommand.FindProcessByName` /
/// `WindowsBackend.ProcessExists` strip a trailing `.exe` ONCE up front
/// (`ToLower().EndsWith(".exe")`, OrdinalIgnoreCase-equivalent) and use
/// the STRIPPED name for ALL THREE passes — `foo.exe` is the literal
/// pattern `foo` in regex and wildcard mode too.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
pub(crate) fn process_name_matches(
    names: &[String],
    process_name: &str,
    treat_as_regex: bool,
) -> bool {
    process_name_matches_warned(names, process_name, treat_as_regex, None)
}

/// [`process_name_matches`] with a GUI warning sink for the
/// unevaluatable-pattern case (WAIT FOR PROCESS playback); matching
/// semantics are identical, including the exact-match pass running
/// first — a pattern that literally equals a process name still
/// matches and warns nothing.
pub(crate) fn process_name_matches_warned(
    names: &[String],
    process_name: &str,
    treat_as_regex: bool,
    warn: UnsupportedPatternWarning<'_>,
) -> bool {
    process_name_matches_warned_stoppable(names, process_name, treat_as_regex, warn, &|| false)
}

/// Playback variant of [`process_name_matches_warned`] with the
/// stop flag (WAIT FOR PROCESS polls this): a stop landing
/// during the candidate scan abandons it at the next candidate
/// instead of matching against the whole process list first —
/// on a huge process list (or with a pattern that is slow per
/// candidate) the stop hotkey otherwise appeared dead until
/// the scan finished, and the poll loop's entry check cannot
/// help once the scan has started. Abandoning returns `false`
/// with no verdict: the poll loop re-checks the stop flag and
/// ends the wait, and neither the invalid-pattern panic nor
/// the unsupported-pattern warning fires for the aborted wait.
pub(crate) fn process_name_matches_warned_stoppable(
    names: &[String],
    process_name: &str,
    treat_as_regex: bool,
    warn: UnsupportedPatternWarning<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> bool {
    let stripped = strip_exe_suffix(process_name);
    // .NET Framework `GetProcessesByName("")` does NOT throw — it
    // returns an empty array, so `FindProcessByName` falls through to
    // the full `GetProcesses()` scan where the empty regex / empty
    // `Ext.Like` pattern matches EVERY process name -> true. `""` and
    // a bare `".exe"` therefore report the process as existing.
    // .NET `GetProcessesByName` uses `OrdinalIgnoreCase` — simple case
    // folding, not ASCII-only (`Café` == `CAFÉ`); the fold-only edges
    // ('ſ' == 's', 'ı' == 'i') match too via `fold_case_simple`.
    let folded = fold_case_simple(stripped.as_ref());
    for n in names {
        if is_stopped() {
            return false;
        }
        if fold_case_simple(n) == folded {
            return true;
        }
    }
    if treat_as_regex {
        // `new Regex(stripped)` — case-sensitive, unanchored `IsMatch`.
        // An invalid pattern throws ArgumentException on the playback
        // thread; Rust's convention for "the specified behaviour crashes" is panic!
        // -> the engine's catch_unwind shows "Error executing command
        // ..." and continues (see `dotnet_format_exception`, the
        // IF ITERATION `% 0` panic).
        // EXCEPTION (AC20): a pattern using .NET-only syntax
        // (conditionals, balancing groups, `\G`) is VALID C# — the
        // specified evaluates it — so
        // panicking would take the TRUE branch for a condition that was
        // never evaluated. Those patterns report no match instead, with a
        // log line; only patterns invalid in .NET too keep the panic.
        match compile_user_regex(stripped.as_ref(), false) {
            UserRegex::Ready(re) => {
                for n in names {
                    if is_stopped() {
                        return false;
                    }
                    if re.is_match(n) {
                        return true;
                    }
                }
                false
            }
            UserRegex::Fancy(re) => {
                for n in names {
                    if is_stopped() {
                        return false;
                    }
                    if fancy_is_match_warned(&re, n, stripped.as_ref(), warn) {
                        return true;
                    }
                }
                false
            }
            UserRegex::Balancing(re) => {
                for n in names {
                    if is_stopped() {
                        return false;
                    }
                    if re.is_match_warned(n, warn) {
                        return true;
                    }
                }
                false
            }
            UserRegex::UnsupportedDotNet(what) => {
                if !is_stopped() {
                    warn_unsupported_process_pattern(warn, stripped.as_ref(), what);
                }
                false
            }
            UserRegex::Invalid(e) => {
                if is_stopped() {
                    false
                } else {
                    panic!("parsing \"{stripped}\": {e}")
                }
            }
        }
    } else {
        for n in names {
            if is_stopped() {
                return false;
            }
            if like(n, stripped.as_ref()) {
                return true;
            }
        }
        false
    }
}

/// `btnTest_Click`-facing variant of [`process_name_matches`]: `None`
/// where the specified `FindProcessByName` throws — an invalid regex pattern
/// (`new Regex` ArgumentException, reached only after the exact-match
/// pass fails, like the specified behaviour ordering). An empty stripped name is
/// NOT an error: `GetProcessesByName("")` returns an empty array and
/// the full-scan fallback matches every process. The edit dialog maps
/// `None` to "Error. Could not test the IF command." —
/// `BaseEditIfForm.btnTest_Click`'s catch-all.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
pub(crate) fn process_name_matches_checked(
    names: &[String],
    process_name: &str,
    treat_as_regex: bool,
) -> Option<bool> {
    process_name_matches_checked_warned(names, process_name, treat_as_regex, None)
}

/// [`process_name_matches_checked`] with a GUI warning sink for
/// the unevaluatable-pattern case (IF PROCESS EXISTS playback);
/// the btnTest caller keeps the stderr-logging wrapper above.
pub(crate) fn process_name_matches_checked_warned(
    names: &[String],
    process_name: &str,
    treat_as_regex: bool,
    warn: UnsupportedPatternWarning<'_>,
) -> Option<bool> {
    process_name_matches_checked_warned_stoppable(
        names,
        process_name,
        treat_as_regex,
        warn,
        &|| false,
    )
}

/// Playback variant of [`process_name_matches_checked_warned`]
/// with the stop flag: a stop landing during the candidate
/// scan abandons it at the next candidate instead of matching
/// against the whole process list first — on a huge process
/// list (or with a pattern that is slow per candidate) the
/// stop hotkey otherwise appeared dead until the scan
/// finished, and the command's entry check cannot help once
/// the scan has started. Abandoning returns `Some(false)`
/// with no verdict: the command re-checks the stop flag
/// before reporting an error or applying the branch jump, so
/// neither happens, and no unsupported-pattern warning queues
/// for the aborted check. The edit dialog's Test button keeps
/// the unstoppable form above.
pub(crate) fn process_name_matches_checked_warned_stoppable(
    names: &[String],
    process_name: &str,
    treat_as_regex: bool,
    warn: UnsupportedPatternWarning<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    let stripped = strip_exe_suffix(process_name);
    let folded = fold_case_simple(stripped.as_ref());
    for n in names {
        if is_stopped() {
            return Some(false);
        }
        if fold_case_simple(n) == folded {
            return Some(true);
        }
    }
    if treat_as_regex {
        // .NET-only syntax (AC20) mirrors `process_name_matches`: valid
        // C#, unevaluatable here — `Some(false)`, never a panic, so the
        // dialog's Test button agrees with playback's false branch.
        // Invalid-in-both patterns stay `None` (the specified ctor throw).
        return match compile_user_regex(stripped.as_ref(), false) {
            UserRegex::Ready(re) => {
                for n in names {
                    if is_stopped() {
                        return Some(false);
                    }
                    if re.is_match(n) {
                        return Some(true);
                    }
                }
                Some(false)
            }
            UserRegex::Fancy(re) => {
                for n in names {
                    if is_stopped() {
                        return Some(false);
                    }
                    if fancy_is_match_warned(&re, n, stripped.as_ref(), warn) {
                        return Some(true);
                    }
                }
                Some(false)
            }
            UserRegex::Balancing(re) => {
                for n in names {
                    if is_stopped() {
                        return Some(false);
                    }
                    if re.is_match_warned(n, warn) {
                        return Some(true);
                    }
                }
                Some(false)
            }
            UserRegex::UnsupportedDotNet(what) => {
                if !is_stopped() {
                    warn_unsupported_process_pattern(warn, stripped.as_ref(), what);
                }
                Some(false)
            }
            UserRegex::Invalid(_) => {
                if is_stopped() {
                    Some(false)
                } else {
                    None
                }
            }
        };
    }
    for n in names {
        if is_stopped() {
            return Some(false);
        }
        if like(n, stripped.as_ref()) {
            return Some(true);
        }
    }
    Some(false)
}

/// Restore a kernel-truncated process name from the executable
/// basename — the macOS `p_comm` field holds at most `MAXCOMLEN`
/// (16) chars, so a longer-named process only ever matched its
/// 16-char prefix and `IF PROCESS EXISTS "<full name>"` missed it
/// (the Linux scan already restores its 15-byte `comm` the same
/// way). The prefix proof keeps independently-set names intact: the
/// basename replaces `comm` only when `comm` is exactly its
/// truncated prefix.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn restore_truncated_process_name(
    comm: &str,
    exe_basename: Option<&str>,
    trunc_len: usize,
) -> String {
    if comm.len() == trunc_len {
        if let Some(base) = exe_basename {
            if base.len() > trunc_len && base.starts_with(comm) {
                return base.to_string();
            }
        }
    }
    comm.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec!["notepad".into(), "chrome".into(), "Code".into()]
    }

    #[test]
    fn exact_match_case_insensitive() {
        assert!(process_name_matches(&names(), "Notepad", false));
        assert!(process_name_matches(&names(), "NOTEPAD.EXE", false));
        assert!(!process_name_matches(&names(), "firefox", false));
    }

    #[test]
    fn wildcard_like() {
        assert!(process_name_matches(&names(), "*chrom*", false));
        assert!(process_name_matches(&names(), "co?e", false));
        assert!(!process_name_matches(&names(), "co?d", false));
    }

    #[test]
    fn exe_suffix_stripped_for_regex_and_wildcard() {
        // C# strips ".exe" ONCE up front — the regex and Like passes see
        // the stripped name too. These patterns only match BECAUSE the
        // suffix was stripped (the exact pass can't short-circuit):
        // "chrom." as a regex hits "chrome"; raw "chrom..exe" would not.
        assert!(process_name_matches(&names(), "chrom..exe", true));
        // Wildcard: "co*" hits "chrome"/"Code"; raw "co*.exe" would not.
        assert!(process_name_matches(&names(), "co*.EXE", false));
        // "*.exe" strips to "*" — the wildcard then matches everything.
        assert!(process_name_matches(&names(), "*.exe", false));
        // Only ONE suffix is stripped: "chrom..exe.exe" -> "chrom..exe",
        // a 10-char regex no listed name can satisfy.
        assert!(!process_name_matches(&names(), "chrom..exe.exe", true));
    }

    #[test]
    fn regex_is_case_sensitive_like_csharp() {
        // `new Regex(name)` has no IgnoreCase: "Notep." must NOT match
        // "notepad" but "notep." must.
        assert!(!process_name_matches(&names(), "Notep.", true));
        assert!(process_name_matches(&names(), "notep.", true));
    }

    #[test]
    fn invalid_regex_panics_like_csharp_argument_exception() {
        // `new Regex(name)` throws ArgumentException — fatal on the
        // playback thread. Rust panics into the engine's catch_unwind.
        assert!(std::panic::catch_unwind(|| {
            process_name_matches(&names(), "([", true);
        })
        .is_err());
    }

    #[test]
    fn dotnet_only_pattern_reports_no_match_instead_of_panicking() {
        // DOC-4/AC20: a pattern no engine here can evaluate (a
        // general-expression condition, not a .NET construct) must
        // report no match — never panic into the engine's
        // catch_unwind, which would continue inside the IF body
        // (the TRUE branch) for a condition that was never
        // evaluated. The checked variant agrees with Some(false).
        assert!(!process_name_matches(&names(), "(?(a|b)c|d)chrome", true));
        assert_eq!(
            process_name_matches_checked(&names(), "(?(a|b)c|d)chrome", true),
            Some(false)
        );
        // An explicitly numbered group past the old 10,000 sanity
        // bound evaluates now (sparse capture slots).
        assert!(process_name_matches(
            &names(),
            "(?<d>c)(?<-d>)(?<10001>h)rome",
            true
        ));
        // Balancing groups themselves evaluate now, and so does
        // class subtraction inside one.
        assert!(process_name_matches(
            &names(),
            "(?<open>chr)(?<close-open>ome)",
            true
        ));
        assert!(process_name_matches(
            &names(),
            "(?<d>c)(?<-d>)[a-z-[x]]rome",
            true
        ));
        assert!(!process_name_matches(
            &names(),
            "(?<d>c)(?<-d>)[a-z-[h]]rome",
            true
        ));
    }

    #[test]
    fn unsupported_pattern_warns_through_sink_only_when_regex_pass_reached() {
        // Playback (IF/WAIT FOR PROCESS) routes the unevaluatable
        // pattern through the GUI warning sink instead of the
        // stderr-only log; the exact-match pass still runs first,
        // so a pattern literally equal to a process name matches
        // and warns nothing, and a valid pattern never warns.
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        assert!(!process_name_matches_warned(
            &names(),
            "(?(a|b)c|d)chrome.exe",
            true,
            Some(&sink)
        ));
        assert_eq!(
            process_name_matches_checked_warned(&names(), "(?(a|b)c|d)chrome", true, Some(&sink)),
            Some(false)
        );
        // The sink sees the ".exe"-stripped pattern both times (the
        // host queue dedupes by it); branch results are unchanged.
        let seen = warnings.borrow();
        assert_eq!(seen.len(), 2, "warnings: {seen:?}");
        assert!(seen
            .iter()
            .all(|(k, _)| k == "unmatchable-process-regex:(?(a|b)c|d)chrome"));
        // The shared warning names the pattern, not a command, so
        // IF PROCESS EXISTS and WAIT FOR PROCESS dedupe to one
        // GUI warning for the same pattern.
        let msg = &seen[0].1;
        assert!(msg.contains("(?(a|b)c|d)chrome"), "{msg}");
        assert!(!msg.contains("IF PROCESS EXISTS"), "{msg}");
        assert!(seen.iter().all(|(_, m)| m == msg));
        drop(seen);
        warnings.borrow_mut().clear();
        let literal = vec!["(?(a|b)c|d)chrome".to_string()];
        assert!(process_name_matches_warned(
            &literal,
            "(?(a|b)c|d)chrome",
            true,
            Some(&sink)
        ));
        assert!(process_name_matches_warned(
            &names(),
            "chrom.",
            true,
            Some(&sink)
        ));
        assert!(warnings.borrow().is_empty());
    }

    #[test]
    fn step_limit_abort_warns_through_sink() {
        // IF/WAIT FOR PROCESS with a catastrophic pattern: the
        // backtracking engines give up and report no match. That
        // used to log to stderr per process name per poll and
        // never reach the GUI; playback now queues the warn-once
        // warning through the same sink as the unsupported case,
        // branch results unchanged.
        let names = vec![format!("{}b", "a".repeat(24))];
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        let fancy_pat = r"^(a+)+\1$";
        assert!(!process_name_matches_warned(
            &names,
            fancy_pat,
            true,
            Some(&sink)
        ));
        assert_eq!(
            process_name_matches_checked_warned(&names, fancy_pat, true, Some(&sink)),
            Some(false)
        );
        let balancing_pat = r"(?n)^(a+)+$";
        assert!(!process_name_matches_warned(
            &names,
            balancing_pat,
            true,
            Some(&sink)
        ));
        let seen = warnings.borrow();
        assert_eq!(seen.len(), 3, "warnings: {seen:?}");
        assert_eq!(seen[0].0, format!("regex-match-aborted:{fancy_pat}"));
        assert_eq!(seen[0], seen[1], "identical key+message dedupes");
        assert_eq!(seen[2].0, format!("regex-match-aborted:{balancing_pat}"));
        assert!(seen.iter().all(|(_, m)| m.contains("treating as no match")));
    }

    #[test]
    fn step_limit_pattern_with_zero_candidates_does_not_warn() {
        // Pinned verdict: a step-limit abort is a property of
        // (pattern, candidate), not of the pattern alone, so
        // with zero candidates there is nothing to warn about
        // — the false branch is the correct answer (no process
        // could match), exactly as a scan over an empty process
        // list never evaluates the regex at all. Probing a
        // synthetic candidate instead would be wrong both
        // ways: an empty/short probe evaluates these patterns
        // instantly (no warning), while a long synthetic probe
        // that does blow the budget would claim "treating as
        // no match" for a run where every real candidate was
        // judged correctly — and would still miss patterns
        // catastrophic only on other alphabets/shapes. The
        // warning therefore fires only when a real candidate
        // actually exhausts the budget (pinned above).
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        for pat in [r"^(a+)+\1$", r"(?n)^(a+)+$"] {
            assert!(!process_name_matches_warned(&[], pat, true, Some(&sink)));
            assert_eq!(
                process_name_matches_checked_warned(&[], pat, true, Some(&sink)),
                Some(false)
            );
            // Benign real candidates (including an empty name)
            // also evaluate without warning: the same pattern
            // is only catastrophic on a long run of `a`s.
            for name in ["", "chrome"] {
                let names = vec![name.to_string()];
                assert!(!process_name_matches_warned(&names, pat, true, Some(&sink)));
            }
        }
        assert!(
            warnings.borrow().is_empty(),
            "warnings: {:?}",
            warnings.borrow()
        );
    }

    #[test]
    fn dotnet_lookaround_and_backref_patterns_evaluate() {
        // DOC-4/AC20: lookahead/backrefs are valid .NET and `fancy-regex`
        // evaluates them now — a non-matching title is false, a matching
        // one is true (not a blanket false for every .NET-only pattern).
        assert!(!process_name_matches(&names(), "(?=x)chrome", true));
        assert!(!process_name_matches(&names(), "(\\w)\\1", true));
        assert_eq!(
            process_name_matches_checked(&names(), "(?=x)chrome", true),
            Some(false)
        );
        // "bookkeeper" has doubled letters, so the backref matches.
        let doubled = vec!["bookkeeper".to_string()];
        assert!(process_name_matches(&doubled, "(\\w)\\1", true));
        assert_eq!(
            process_name_matches_checked(&doubled, "(\\w)\\1", true),
            Some(true)
        );
    }

    #[test]
    fn dotnet_named_group_pattern_matches() {
        // DOC-4/AC20: .NET's `(?<name>…)` spelling translates to Rust's
        // `(?P<name>…)` and matches exactly — never the invalid path.
        assert!(process_name_matches(&names(), "(?<n>chr)ome", true));
        assert!(process_name_matches(&names(), "(?'n'chr)ome", true));
        assert_eq!(
            process_name_matches_checked(&names(), "(?<n>chr)ome", true),
            Some(true)
        );
        assert!(!process_name_matches(&names(), "(?<n>chr)omeX", true));
    }

    #[test]
    fn empty_name_matches_everything_like_dotnet_framework() {
        // .NET Framework `GetProcessesByName("")` returns an empty
        // array (no ArgumentException), so the full-scan fallback's
        // empty regex / empty Like pattern matches every process.
        assert!(process_name_matches(&names(), "", false));
        assert!(process_name_matches(&names(), ".EXE", true));
        assert!(process_name_matches(&names(), "", true));
        // An empty process list still reports false — C#'s
        // `GetProcesses()` scan finds nothing to match.
        assert!(!process_name_matches(&[], "", false));
    }

    #[test]
    fn checked_empty_name_returns_some_true() {
        // `btnTest_Click` sees the same match-all result, not an error.
        assert_eq!(
            process_name_matches_checked(&names(), "", false),
            Some(true)
        );
        assert_eq!(
            process_name_matches_checked(&names(), ".EXE", true),
            Some(true)
        );
    }

    #[test]
    fn checked_invalid_regex_returns_none() {
        assert_eq!(process_name_matches_checked(&names(), "([", true), None);
        // An exact-match hit still wins BEFORE the regex is compiled —
        // `FindProcessByName` ordering: a live process literally named
        // "weird(" reports Some(true) even though it is an invalid regex.
        let weird = vec!["weird(".to_string()];
        assert_eq!(
            process_name_matches_checked(&weird, "weird(", true),
            Some(true)
        );
        // Wildcard mode never compiles a regex — always Some.
        assert_eq!(
            process_name_matches_checked(&names(), "notepad([", false),
            Some(false)
        );
    }

    #[test]
    fn exact_match_folds_non_ascii_like_dotnet_ordinal_ignore_case() {
        // .NET `GetProcessesByName` uses OrdinalIgnoreCase — FULL case
        // folding, not ASCII-only: "CAFÉ" == "café". `to_ascii_lowercase`
        // would leave 'É'/'é' distinct and miss this match.
        let cafe = vec!["café".to_string()];
        assert!(process_name_matches(&cafe, "CAFÉ.EXE", false));
        assert!(process_name_matches(&cafe, "Café", false));
        // Same guarantee on the checked (btnTest) variant.
        assert_eq!(
            process_name_matches_checked(&cafe, "CAFÉ", false),
            Some(true)
        );
        // And the negative: a different non-ASCII name still misses.
        let names = vec!["CAFÉ".to_string()];
        assert!(!process_name_matches(&names, "cafe.exe", false));
        // Fold-only edges (ENG-7): 'ſ' folds to 's', 'ı' to 'i'.
        let long_s = vec!["ſerver".to_string()];
        assert!(process_name_matches(&long_s, "SERVER", false));
        let dotless = vec!["fırefox".to_string()];
        assert!(process_name_matches(&dotless, "FIREFOX", false));
    }

    #[test]
    fn restore_truncated_process_name_needs_prefix_proof() {
        // macOS p_comm: 16-char truncation of a longer exe basename.
        assert_eq!(
            restore_truncated_process_name("verylongprocessn", Some("verylongprocessname123"), 16),
            "verylongprocessname123"
        );
        // Exactly-at-limit and short names keep comm even with an exe
        // basename available (independently-set name / script).
        assert_eq!(
            restore_truncated_process_name("verylongprocessn", Some("verylongprocessn"), 16),
            "verylongprocessn"
        );
        assert_eq!(
            restore_truncated_process_name("my-script-name12", Some("python3"), 16),
            "my-script-name12"
        );
        assert_eq!(
            restore_truncated_process_name("Safari", Some("Safari"), 16),
            "Safari"
        );
        // No exe path (other user's process): truncated comm stands.
        assert_eq!(
            restore_truncated_process_name("verylongprocessn", None, 16),
            "verylongprocessn"
        );
    }

    #[test]
    fn unsupported_pattern_log_is_owed_once_per_pattern() {
        // WAIT FOR PROCESS polls `process_name_matches` every
        // 500 ms; the unsupported-pattern log must fire once per
        // distinct pattern, not per poll for the whole wait.
        let pattern = "(?(x|y)z|w)wait-process-dedupe-probe";
        assert!(unsupported_pattern_log_owed(pattern));
        assert!(!unsupported_pattern_log_owed(pattern));
        assert!(!unsupported_pattern_log_owed(pattern));
        // A different pattern still gets its own line.
        assert!(unsupported_pattern_log_owed(
            "(?(x|y)z|w)wait-process-dedupe-probe-2"
        ));
    }

    /// A stop landing during the candidate scan must abandon
    /// it instead of matching against the whole process list
    /// first (IF PROCESS EXISTS on a huge process list: the
    /// entry check in the command cannot help once the scan
    /// has started, so the stop hotkey appeared dead until it
    /// finished). Abandoning returns `Some(false)` with no
    /// verdict — the command re-checks the stop flag and
    /// applies no branch jump — and must not surface the
    /// invalid-pattern `None` or queue the unsupported-pattern
    /// warning for the aborted check.
    #[test]
    fn checked_stoppable_abandons_scan_on_stop() {
        let many: Vec<String> = (0..64).map(|i| format!("proc{i}")).collect();
        // Unstopped, the last candidate matches exactly.
        assert_eq!(
            process_name_matches_checked_warned_stoppable(&many, "proc63", false, None, &|| false),
            Some(true)
        );
        // Stop flips after the first poll: the scan abandons
        // before reaching the matching candidate.
        let polls = std::cell::Cell::new(0usize);
        let stopped_mid_scan = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        assert_eq!(
            process_name_matches_checked_warned_stoppable(
                &many,
                "proc63",
                false,
                None,
                &stopped_mid_scan
            ),
            Some(false),
            "stop during the candidate scan must abandon it"
        );
        // An invalid pattern abandoned mid-scan is not an
        // error verdict either: no `None` for the command to
        // report as an invalid regular expression.
        let polls = std::cell::Cell::new(0usize);
        let stopped_mid_scan = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        assert_eq!(
            process_name_matches_checked_warned_stoppable(
                &many,
                "([",
                true,
                None,
                &stopped_mid_scan
            ),
            Some(false)
        );
        // Already stopped at entry: nothing is scanned, even
        // a first-candidate exact match is not reported.
        assert_eq!(
            process_name_matches_checked_warned_stoppable(&many, "proc0", false, None, &|| true),
            Some(false)
        );
    }

    /// WAIT FOR PROCESS polls the unchecked matcher: a stop
    /// landing during the candidate scan must abandon it like
    /// the checked form above, instead of matching against the
    /// whole process list first. Abandoning returns `false`
    /// with no verdict — no invalid-pattern panic and no
    /// unsupported-pattern warning for the aborted wait.
    #[test]
    fn unchecked_stoppable_abandons_scan_on_stop() {
        let many: Vec<String> = (0..64).map(|i| format!("proc{i}")).collect();
        assert!(process_name_matches_warned_stoppable(
            &many,
            "proc63",
            false,
            None,
            &|| false
        ));
        let polls = std::cell::Cell::new(0usize);
        let stopped_mid_scan = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        assert!(
            !process_name_matches_warned_stoppable(&many, "proc63", false, None, &stopped_mid_scan),
            "stop during the candidate scan must abandon it"
        );
        // Invalid pattern abandoned mid-scan: no panic.
        let polls = std::cell::Cell::new(0usize);
        let stopped_mid_scan = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        assert!(!process_name_matches_warned_stoppable(
            &many,
            "([",
            true,
            None,
            &stopped_mid_scan
        ));
        // Already stopped: even a first-candidate exact match
        // is not reported.
        assert!(!process_name_matches_warned_stoppable(
            &many,
            "proc0",
            false,
            None,
            &|| true
        ));
    }

    #[test]
    fn checked_matches_mirror_unchecked() {
        assert_eq!(
            process_name_matches_checked(&names(), "Notepad", false),
            Some(true)
        );
        assert_eq!(
            process_name_matches_checked(&names(), "*chrom*", false),
            Some(true)
        );
        assert_eq!(
            process_name_matches_checked(&names(), "firefox", false),
            Some(false)
        );
        assert_eq!(
            process_name_matches_checked(&names(), "notep.", true),
            Some(true)
        );
    }
}
