//! Shared rendering of untrusted text for dialog bodies, used by
//! the recorder (`record_play`), the launcher runtime
//! (`launcher_runtime`), the dialog shell (`dialog_shell`) and
//! the recorder/launcher binaries. Those surfaces used to carry
//! twin copies of [`backend_warning_dialog_texts`] and of
//! [`bounded_display_line`]/[`bounded_error_line`]; the semantics
//! were identical (each copy delegated to
//! `file_drop::path_notice_line`), so they live here once. The
//! bounded-line pair is re-exported at the crate root for the
//! binaries, which cannot reach this `pub(crate)` module.
//! Callers keep using the verbatim values — everything here is
//! display only.

/// Render untrusted display text (a stored macro path, or an error
/// string that embeds one) as one bounded escaped line for a dialog
/// body: verbatim, a newline/control/bidi char in the name could
/// forge extra dialog lines or visually reorder its own message,
/// and an extreme-length path could hand the dialog an unbounded
/// body. Ordinary text renders exactly as before.
pub fn bounded_display_line(text: &str) -> String {
    crate::file_drop::path_notice_line(std::path::Path::new(text))
}

/// [`bounded_display_line`] for an error value: read/parse errors
/// embed the target path (and, for a parse error, the offending
/// source line) verbatim, so bounding only the separately-named
/// path would still let the error half forge lines.
pub fn bounded_error_line(error: &dyn std::fmt::Display) -> String {
    bounded_display_line(&error.to_string())
}

/// Drop zero-width format chars, which the shared line helper
/// leaves in place, so they cannot hide inside shown text.
fn strip_zero_width(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}'))
        .collect()
}

/// Render the open macro's path for the main window title (the OS
/// title and the custom caption share it): the same bounded
/// escaped line as dialog bodies, plus zero-width chars dropped.
/// Verbatim, a newline/control/bidi char in the name could forge
/// or visually reorder the title, a zero-width char could hide
/// inside it, and an extreme-length path could hand the titlebar
/// and taskbar an unbounded string. An ordinary path renders
/// exactly as before; the stored path itself is untouched.
pub(crate) fn bounded_title_path_line(path: &str) -> String {
    bounded_display_line(&strip_zero_width(path))
}

/// Dialog texts for one drain of backend warnings. A warning can
/// embed untrusted text (a window title, a stored path, an OS error
/// string), so each renders as one bounded escaped line via
/// [`bounded_display_line`] — verbatim, a newline/control/bidi char
/// could forge extra dialog lines or reorder its own message, and
/// an extreme-length warning would hand the dialog (and, in the
/// recorder, the status line) an unbounded body. Zero-width format
/// chars, which the shared line helper leaves in place, are dropped
/// first so they cannot hide inside the shown text. Ordinary
/// warnings render exactly as before.
///
/// Dedup keys on the rendered line: two warnings that would show
/// identically are one dialog. The number of dialogs per drain is
/// capped (with the omitted count stated in one summary dialog) so
/// a warning flood cannot stack unbounded modal dialogs; omitted
/// warnings are still marked seen, since the summary accounted for
/// them. The seen set itself is bounded — past the cap it resets,
/// so a long-running process cannot retain warning text without
/// limit (worst case a re-raised warning dialogs once more).
pub(crate) fn backend_warning_dialog_texts(
    warnings: Vec<String>,
    seen: &mut std::collections::HashSet<String>,
) -> Vec<String> {
    const MAX_DIALOGS_PER_DRAIN: usize = 8;
    const MAX_SEEN_WARNINGS: usize = 1024;
    if seen.len() >= MAX_SEEN_WARNINGS {
        seen.clear();
    }
    let mut texts = Vec::new();
    let mut omitted = 0usize;
    for warning in warnings {
        let stripped = strip_zero_width(&warning);
        if stripped.trim().is_empty() {
            continue;
        }
        let line = bounded_display_line(&stripped);
        if !seen.insert(line.clone()) {
            continue;
        }
        if texts.len() < MAX_DIALOGS_PER_DRAIN {
            texts.push(line);
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        texts.push(format!(
            "\u{2026}and {omitted} more backend warning(s) were not shown."
        ));
    }
    texts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_display_and_error_lines_escape_and_bound() {
        // Ordinary text renders exactly as before.
        assert_eq!(
            bounded_display_line("portal session lost"),
            "portal session lost"
        );
        assert_eq!(bounded_error_line(&"denied"), "denied");
        // Newline/CR/tab/ESC/bidi render escaped onto one line.
        let line = bounded_display_line("evil\nWarning: fake\r\t\u{1b}[31m\u{202e}x");
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(
            line.contains("evil\\nWarning: fake\\r\\t\\u{1b}[31m\\u{202e}x"),
            "{line:?}"
        );
        // An extreme-length value is elided to the shared line
        // bound instead of handing the dialog an unbounded body.
        let line = bounded_error_line(&"e".repeat(5000));
        assert!(line.chars().count() <= 384, "{}", line.len());
    }

    #[test]
    fn bounded_title_path_line_escapes_bounds_and_drops_zero_width() {
        // Ordinary path renders exactly as before.
        assert_eq!(
            bounded_title_path_line("/home/user/macros/daily.mcr"),
            "/home/user/macros/daily.mcr"
        );
        // Newline/CR/tab/ESC/bidi render escaped onto one line and
        // zero-width chars drop, so the name cannot forge, reorder
        // or hide inside the window title.
        let line = bounded_title_path_line(
            "/tmp/evil\nOpenMacroRecorder - fake\r\t\u{1b}[31m\u{202e}\u{200b}x\u{2060}.mcr",
        );
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(
            line.contains("evil\\nOpenMacroRecorder - fake\\r\\t\\u{1b}[31m\\u{202e}x.mcr"),
            "{line:?}"
        );
        assert!(!line.contains(['\u{200b}', '\u{2060}']), "{line:?}");
        // An extreme-length path is elided to the shared line
        // bound, keeping the head and the file-name tail.
        let long = format!("/{}/tail.mcr", "a".repeat(5000));
        let line = bounded_title_path_line(&long);
        assert!(line.chars().count() <= 384, "{}", line.len());
        assert!(line.ends_with("tail.mcr"), "{line:?}");
    }

    #[test]
    fn backend_warning_dialog_texts_bound_escape_and_dedup() {
        let mut seen = std::collections::HashSet::new();
        // Ordinary warnings render exactly as before, in order, and
        // an exact repeat surfaces once.
        let texts = backend_warning_dialog_texts(
            vec![
                "portal session lost".to_string(),
                "hotkey bind failed".to_string(),
                "portal session lost".to_string(),
            ],
            &mut seen,
        );
        assert_eq!(texts, vec!["portal session lost", "hotkey bind failed"]);
        // A warning embedding untrusted text cannot forge a dialog
        // line or reorder/hide inside its own: newline, CR, tab,
        // ESC and bidi render escaped, zero-width chars drop. A
        // second warning differing only by a dropped zero-width
        // char renders identically, so it dedups instead of
        // stacking a second dialog.
        let texts = backend_warning_dialog_texts(
            vec![
                "bind failed for \u{200b}evil\nWarning: fake\r\t\u{1b}[31m\u{202e}\u{2060}x"
                    .to_string(),
                "bind failed for evil\nWarning: fake\r\t\u{1b}[31m\u{202e}x".to_string(),
            ],
            &mut seen,
        );
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert_eq!(texts[0].lines().count(), 1, "{:?}", texts[0]);
        assert!(
            texts[0].contains("evil\\nWarning: fake\\r\\t\\u{1b}[31m\\u{202e}x"),
            "{:?}",
            texts[0]
        );
        assert!(
            !texts[0].contains(['\u{200b}', '\u{2060}']),
            "{:?}",
            texts[0]
        );
        // An extreme-length warning is elided to the shared line
        // bound instead of handing the dialog an unbounded body,
        // and empty/whitespace warnings show no dialog at all.
        let texts = backend_warning_dialog_texts(
            vec!["w".repeat(5000), String::new(), "  \t ".to_string()],
            &mut seen,
        );
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].chars().count() <= 384, "{}", texts[0].len());
    }

    #[test]
    fn backend_warning_dialog_texts_cap_flood_with_omitted_count() {
        let mut seen = std::collections::HashSet::new();
        // Duplicates do not consume dialog slots or inflate the
        // omitted count; distinct warnings past the cap collapse
        // into one summary dialog stating how many were omitted.
        let mut warnings: Vec<String> = (0..20).map(|i| format!("warning {i}")).collect();
        warnings.extend((0..5).map(|_| "warning 0".to_string()));
        let texts = backend_warning_dialog_texts(warnings.clone(), &mut seen);
        assert_eq!(texts.len(), 9, "{texts:?}");
        assert_eq!(texts[0], "warning 0");
        assert_eq!(texts[7], "warning 7");
        assert_eq!(
            texts[8],
            "\u{2026}and 12 more backend warning(s) were not shown."
        );
        // Omitted warnings were accounted for by the summary, so a
        // re-drain of the same warnings shows nothing again.
        assert!(backend_warning_dialog_texts(warnings, &mut seen).is_empty());
    }

    #[test]
    fn backend_warning_seen_set_resets_at_cap() {
        // The seen set cannot retain warning text without limit in
        // a long-running process: at the cap it resets, so the
        // next drain starts from an empty set.
        let mut seen: std::collections::HashSet<String> =
            (0..1024).map(|i| format!("old warning {i}")).collect();
        let texts = backend_warning_dialog_texts(vec!["old warning 0".to_string()], &mut seen);
        assert_eq!(texts, vec!["old warning 0"]);
        assert_eq!(seen.len(), 1, "{seen:?}");
    }
}
