//! Shared rendering of untrusted text for dialog bodies, used by
//! the recorder (`record_play`), the launcher runtime
//! (`launcher_runtime`), the dialog shell (`dialog_shell`), the
//! file-drop notices (`file_drop`) and the recorder/launcher
//! binaries. Those surfaces used to carry twin copies of
//! [`backend_warning_dialog_texts`] and of
//! [`bounded_display_line`]/[`bounded_error_line`]; the semantics
//! were identical, so they live here once. The bounded-line pair
//! is re-exported at the crate root for the binaries, which
//! cannot reach this `pub(crate)` module. Callers keep using the
//! verbatim values — everything here is display only.
//!
//! Deliberately separate renderings stay with their owners: the
//! playback dialog cap (`record_play`) is length-only because its
//! text may span lines, the fallback prompt (`fallback_prompt`)
//! keeps real newlines in its body, and the registered-user
//! display (`licensing`) collapses whitespace instead of escaping.

use openrecorder_engine::display_text::{
    bounded_display_line as shared_bounded_display_line, is_joining_context, BoundedLineMode,
};

/// Render untrusted display text (a stored macro path, a dropped
/// file name, or an error string that embeds one) as one bounded
/// escaped line for a dialog body or log line. The rendering —
/// including which invisible or blank-placeholder chars escape
/// and which script-context spelling renders as written — is
/// shared with the engine warning line and the app CLI/prompt
/// line ([`openrecorder_engine::display_text`]) so the sets
/// cannot drift between surfaces; this mode escapes every
/// invisible char, joiners included, so two names differing
/// only by one stay visibly distinct.
pub fn bounded_display_line(text: &str) -> String {
    shared_bounded_display_line(text, BoundedLineMode::EscapeInvisible)
}

/// [`bounded_display_line`] for title/label surfaces, where a
/// ZWNJ/ZWJ in joining context renders as written (emoji sequence,
/// complex-script word) instead of escaping; every other invisible
/// format char still escapes, and an isolated joiner still does.
pub(crate) fn bounded_joining_display_line(text: &str) -> String {
    shared_bounded_display_line(text, BoundedLineMode::KeepJoining)
}

/// [`bounded_display_line`] for an error value: read/parse errors
/// embed the target path (and, for a parse error, the offending
/// source line) verbatim, so bounding only the separately-named
/// path would still let the error half forge lines.
pub fn bounded_error_line(error: &dyn std::fmt::Display) -> String {
    bounded_display_line(&error.to_string())
}

/// Most chars handed to a native message box body. The playback
/// host already bounds its MESSAGE BOX / IF MESSAGE / error text
/// to 4096 chars plus a short truncation marker, and the Linux
/// fallback prompt caps at 4096; the extra allowance here lets
/// that pre-bounded text through unchanged while still bounding
/// the surfaces that reach a native box unbounded (an edit-dialog
/// IF/MESSAGE test of macro text, a launcher playback message, a
/// notice embedding user text). A native box wraps but does not
/// scroll, so megabytes would stall layout and grow the box past
/// the screen with its buttons unreachable.
const MAX_MESSAGE_BODY_CHARS: usize = 4096 + 128;
/// Most chars in a native message box title bar, which shows one
/// short line however long the caption handed to it is.
const MAX_MESSAGE_TITLE_CHARS: usize = 256;

/// Display text for a native message box body: verbatim up to
/// [`MAX_MESSAGE_BODY_CHARS`], then cut with an explicit
/// truncation marker — never a silent clip. The scan stops at
/// the bound, so a huge macro-controlled payload is not walked
/// whole on the UI thread. Real newlines stay: a message body is
/// multiline, unlike the one-line renderings above.
pub(crate) fn bounded_message_body(text: &str) -> String {
    match text.char_indices().nth(MAX_MESSAGE_BODY_CHARS) {
        None => text.to_string(),
        // Grapheme-safe head within the same char budget: a
        // cluster straddling the cap drops whole instead of
        // leaving half of itself against the marker.
        Some(_) => format!(
            "{}\n\u{2026} (truncated)",
            openrecorder_app::grapheme_safe_head(text, MAX_MESSAGE_BODY_CHARS)
                .trim_end_matches(['\r', '\n'])
        ),
    }
}

/// Display text for a native message box title: verbatim when
/// short, otherwise middle-elided to [`MAX_MESSAGE_TITLE_CHARS`]
/// chars (head and tail kept, ellipsis marked) with control
/// characters flattened to spaces — a title bar shows one line,
/// so an embedded newline/control could only clip or garble it.
/// Invisible format chars (zero-width, bidi controls, soft
/// hyphen, BOM, tag chars outside a flag sequence) and blank
/// placeholders outside their script (Hangul fillers, the
/// braille blank, stray variation selectors) escape, like the
/// window-title path and the fallback prompt title render them,
/// so a macro-authored caption differing from a plain one only
/// by an isolated zero-width char cannot impersonate it in its
/// own title bar; a ZWNJ/ZWJ in joining context stays, so emoji
/// and complex-script captions render as written, and
/// RTL-script letters are untouched. The cap bounds the
/// escaped form. Head and tail scans are bounded; the middle is
/// never walked.
pub(crate) fn bounded_message_title(title: &str) -> String {
    openrecorder_engine::display_text::bounded_title_line(title, MAX_MESSAGE_TITLE_CHARS, 192)
}

/// Drop zero-width format chars for the backend-warning dedup
/// key only, never for the shown text: a warning differing from
/// an earlier one only by a zero-width char is the same warning
/// shown once, but the dialog that does show escapes the char
/// like every other display surface, so a name inside the
/// warning cannot impersonate the plain name. A ZWNJ/ZWJ in
/// joining context stays in the key too: dropping it would
/// merge warnings whose emoji sequence / complex-script word
/// genuinely differs.
fn strip_zero_width(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            !matches!(c, '\u{200b}' | '\u{2060}')
                && !(matches!(c, '\u{200c}' | '\u{200d}')
                    && !is_joining_context(
                        i.checked_sub(1).map(|j| chars[j]),
                        chars.get(i + 1).copied(),
                    ))
        })
        .map(|(_, c)| *c)
        .collect()
}

/// Render the open macro's path for the main window title (the OS
/// title and the custom caption share it, as do the launcher row
/// and Recent labels): the same bounded escaped line as dialog
/// bodies, with a ZWNJ/ZWJ in joining context kept as written so
/// an emoji sequence or complex-script name does not decompose.
/// Every other invisible format char escapes — the zero-width
/// space/word joiner and an isolated joiner included, like the
/// bidi controls, BOM, soft hyphen and tag chars already did —
/// so a name differing only by one cannot impersonate the plain
/// name in the title, and a name of nothing but zero-width chars
/// stays visibly a name instead of reading as Untitled. Verbatim,
/// a newline/control/bidi char in the name could forge or
/// visually reorder the title, and an extreme-length path could
/// hand the titlebar and taskbar an unbounded string. An ordinary
/// path renders exactly as before; the stored path itself is
/// untouched.
pub fn bounded_title_path_line(path: &str) -> String {
    bounded_joining_display_line(path)
}

/// Dialog texts for one drain of backend warnings. A warning can
/// embed untrusted text (a window title, a stored path, an OS error
/// string), so each renders as one bounded escaped line via
/// [`bounded_joining_display_line`] — verbatim, a newline/control/
/// bidi char could forge extra dialog lines or reorder its own
/// message, and an extreme-length warning would hand the dialog
/// (and, in the recorder, the status line) an unbounded body.
/// Isolated zero-width chars escape like the other invisible
/// format chars (a joining ZWNJ/ZWJ stays as written), so a name
/// inside the warning cannot impersonate the plain name.
/// Ordinary warnings render exactly as before.
///
/// Dedup keys on the line rendered with zero-width chars
/// stripped: two warnings differing only by such a char are one
/// dialog, shown with the first one's escaping. The key is
/// internal only and never shown. The number of dialogs per drain is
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
        let key = bounded_joining_display_line(&stripped);
        if !seen.insert(key) {
            continue;
        }
        let line = bounded_joining_display_line(&warning);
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
    fn bounded_display_line_elision_boundary_is_exact() {
        // Exactly at the cap nothing is elided; one char over, the
        // middle elides to a 255-char head, an ellipsis and a
        // 128-char tail (384 total), keeping the file-name tail.
        let at_cap = "a".repeat(384);
        assert_eq!(bounded_display_line(&at_cap), at_cap);
        let over = format!("{}tail.mcr", "a".repeat(385));
        let line = bounded_display_line(&over);
        assert_eq!(line.chars().count(), 384, "{line:?}");
        assert_eq!(
            line,
            format!("{}\u{2026}{}tail.mcr", "a".repeat(255), "a".repeat(120))
        );
        // The cap counts the escaped form, not the raw input: a
        // newline renders as two chars, so 384 raw chars with one
        // newline render as 385 and already exceed it and elide.
        let escaped_over = format!("\n{}", "b".repeat(383));
        let line = bounded_display_line(&escaped_over);
        assert_eq!(line.chars().count(), 384, "{line:?}");
        assert!(line.starts_with("\\n"), "{line:?}");
        assert!(line.contains('\u{2026}'), "{line:?}");
        // Zero-width format chars and the soft hyphen are escaped,
        // not dropped, so names differing only by an invisible
        // char stay visibly distinct; ordinary Unicode (combining
        // marks, emoji, variation selectors) is untouched.
        assert_eq!(
            bounded_display_line("a\u{200b}b\u{2060}c\u{00ad}d\u{feff}e"),
            "a\\u{200b}b\\u{2060}c\\u{ad}d\\u{feff}e"
        );
        assert_eq!(
            bounded_display_line("e\u{301} \u{1f600}\u{fe0f}"),
            "e\u{301} \u{1f600}\u{fe0f}"
        );
        // Idempotent on an already-rendered line, which the
        // file-drop notices rely on when re-rendered for display.
        let once = bounded_display_line("evil\n\u{202e}name.mcr");
        assert_eq!(bounded_display_line(&once), once);
    }

    #[test]
    fn bounded_message_body_and_title_bound_with_marker() {
        // Ordinary multiline message text passes verbatim.
        assert_eq!(bounded_message_body("line1\nline2"), "line1\nline2");
        assert_eq!(bounded_message_title("Question"), "Question");
        // Text already bounded by the playback host (4096 chars
        // plus its marker) passes unchanged, marker included.
        let prebounded = format!("{}\u{2026} (100000 chars total)", "x".repeat(4096));
        assert_eq!(bounded_message_body(&prebounded), prebounded);
        // A huge body is cut at the bound with an explicit marker
        // instead of growing a native box past the screen.
        let body = bounded_message_body(&"y".repeat(100_000));
        assert!(
            body.chars().count() <= MAX_MESSAGE_BODY_CHARS + 16,
            "{}",
            body.len()
        );
        assert!(body.ends_with("\u{2026} (truncated)"), "{body:.40}");
        // A long title middle-elides to the cap, keeping head and
        // tail; controls flatten so the one-line bar cannot garble.
        let title = bounded_message_title(&format!("head\n{}\u{1b}tail", "t".repeat(1000)));
        assert_eq!(title.chars().count(), MAX_MESSAGE_TITLE_CHARS, "{title:?}");
        assert!(title.starts_with("head "), "{title:?}");
        assert!(title.ends_with(" tail"), "{title:?}");
        assert!(title.contains('\u{2026}'), "{title:?}");
        assert!(!title.chars().any(|c| c.is_control()), "{title:?}");
    }

    #[test]
    fn bounded_message_body_never_splits_grapheme_cluster() {
        // A verbatim body cut drops a straddling cluster whole:
        // no half flag pair, dangling joiner sequence, stray tag
        // chars or bare base letter against the marker.
        for (cluster, kept) in [
            ("e\u{301}", 1),
            ("\u{1f1fb}\u{1f1f3}", 1),
            ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 2),
            (
                "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
                3,
            ),
        ] {
            let prefix = "x".repeat(MAX_MESSAGE_BODY_CHARS - kept);
            assert_eq!(
                bounded_message_body(&format!("{prefix}{cluster}TAIL")),
                format!("{prefix}\n\u{2026} (truncated)"),
                "{cluster:?}"
            );
        }
    }

    #[test]
    fn bounded_title_path_line_escapes_bounds_and_zero_width() {
        // Ordinary path renders exactly as before.
        assert_eq!(
            bounded_title_path_line("/home/user/macros/daily.mcr"),
            "/home/user/macros/daily.mcr"
        );
        // Newline/CR/tab/ESC/bidi and zero-width chars render
        // escaped onto one line, so the name cannot forge, reorder
        // or hide inside the window title — and cannot impersonate
        // the plain name either: dropping an isolated zero-width
        // char would show `safe\u{200b}.mcr` exactly as `safe.mcr`,
        // while every other invisible format char on this surface
        // (bidi, BOM, soft hyphen, tag chars) already escapes.
        let line = bounded_title_path_line(
            "/tmp/evil\nOpenMacroRecorder - fake\r\t\u{1b}[31m\u{202e}\u{200b}x\u{2060}.mcr",
        );
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(
            line.contains(
                "evil\\nOpenMacroRecorder - fake\\r\\t\\u{1b}[31m\\u{202e}\\u{200b}x\\u{2060}.mcr"
            ),
            "{line:?}"
        );
        assert!(!line.contains(['\u{200b}', '\u{2060}']), "{line:?}");
        // An extreme-length path is elided to the shared line
        // bound, keeping the head and the file-name tail.
        let long = format!("/{}/tail.mcr", "a".repeat(5000));
        let line = bounded_title_path_line(&long);
        assert!(line.chars().count() <= 384, "{}", line.len());
        assert!(line.ends_with("tail.mcr"), "{line:?}");
        // A name differing from a plain one only by an isolated
        // zero-width char stays visibly distinct from it, like a
        // name differing by a BOM or a soft hyphen already did.
        assert_eq!(
            bounded_title_path_line("/tmp/safe\u{200b}.mcr"),
            "/tmp/safe\\u{200b}.mcr"
        );
        assert_ne!(
            bounded_title_path_line("/tmp/safe\u{200b}.mcr"),
            bounded_title_path_line("/tmp/safe.mcr")
        );
        assert_eq!(
            bounded_title_path_line("a\u{feff}b\u{180e}c\u{00ad}d"),
            "a\\u{feff}b\\u{180e}c\\u{ad}d"
        );
        // Empty stays empty (the Untitled title), but a name of
        // nothing but zero-width chars escapes instead of
        // rendering as no name at all.
        assert_eq!(bounded_title_path_line(""), "");
        assert_eq!(
            bounded_title_path_line("\u{200b}\u{2060}"),
            "\\u{200b}\\u{2060}"
        );
    }

    #[test]
    fn invisible_format_set_covers_later_format_chars() {
        // Format chars past the original set — invisible operators,
        // deprecated format chars, annotation anchors, the
        // combining grapheme joiner and the Mongolian vowel
        // separator — escape like the zero-width/bidi set, so a
        // name carrying them cannot impersonate the plain name.
        assert_eq!(
            bounded_display_line(
                "a\u{2061}b\u{2064}c\u{206a}d\u{206f}e\u{fff9}f\u{fffb}g\u{034f}h\u{180e}i"
            ),
            "a\\u{2061}b\\u{2064}c\\u{206a}d\\u{206f}e\\u{fff9}f\\u{fffb}g\\u{34f}h\\u{180e}i"
        );
    }

    #[test]
    fn tag_filler_and_blank_chars_escape_outside_script_context() {
        // Tag chars, Hangul fillers and the braille blank render
        // blank outside their script context, so a stored name
        // carrying them could look empty or impersonate the
        // space-separated plain name. Labels, notices and
        // message titles all escape them.
        let label = bounded_title_path_line(
            "/tmp/safe\u{e0067}\u{3164}\u{ffa0}\u{115f}\u{1160}\u{2800}txt.mcr",
        );
        assert_eq!(
            label,
            "/tmp/safe\\u{e0067}\\u{3164}\\u{ffa0}\\u{115f}\\u{1160}\\u{2800}txt.mcr"
        );
        assert_eq!(
            bounded_display_line("\u{e0001}\u{e0020}\u{e007f}"),
            "\\u{e0001}\\u{e0020}\\u{e007f}"
        );
        assert_eq!(
            bounded_message_title("Safe\u{e0067}\u{3164}\u{2800}txt"),
            "Safe\\u{e0067}\\u{3164}\\u{2800}txt"
        );
        // A name of nothing but blank placeholders is visibly
        // non-empty as a row label.
        assert_eq!(
            bounded_title_path_line("\u{3164}\u{2800}"),
            "\\u{3164}\\u{2800}"
        );
        // The same chars in their script context render as
        // written: a subdivision-flag tag sequence, braille word
        // spacing, and Hangul jamo fillers beside Hangul letters.
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(bounded_title_path_line(england), england);
        assert_eq!(bounded_message_title(england), england);
        let braille = "\u{2801}\u{2800}\u{2803}";
        assert_eq!(bounded_title_path_line(braille), braille);
        assert_eq!(bounded_message_title(braille), braille);
        let hangul = "\u{115f}\u{1161} \u{1100}\u{1160} \u{3131}\u{3164} \u{ffa0}\u{ffa1}";
        assert_eq!(bounded_title_path_line(hangul), hangul);
        // An unterminated or space-carrying tag run after the flag
        // base is hidden text, not a flag: it escapes.
        assert_eq!(
            bounded_title_path_line("\u{1f3f4}\u{e0067}\u{e0062}x"),
            "\u{1f3f4}\\u{e0067}\\u{e0062}x"
        );
        assert_eq!(
            bounded_title_path_line("\u{1f3f4}\u{e0020}\u{e007f}"),
            "\u{1f3f4}\\u{e0020}\\u{e007f}"
        );
    }

    #[test]
    fn stray_variation_selectors_and_default_ignorables_escape() {
        // A variation selector after a graphic base selects a
        // glyph form and stays; stray, space-flanked or doubled
        // selectors only hide, so they escape. The unassigned
        // default-ignorable gaps (U+2065, specials, tag/VS plane)
        // and the Khmer inherent vowels escape likewise.
        assert_eq!(
            bounded_title_path_line("\u{2764}\u{fe0f} \u{845b}\u{e0100}"),
            "\u{2764}\u{fe0f} \u{845b}\u{e0100}"
        );
        assert_eq!(
            bounded_title_path_line("\u{fe0f}a \u{fe0f}b\u{fe0f}\u{fe0f}"),
            "\\u{fe0f}a \\u{fe0f}b\u{fe0f}\\u{fe0f}"
        );
        assert_eq!(
            bounded_display_line("a\u{2065}b\u{fff0}c\u{fff8}d\u{e0000}e\u{17b4}f"),
            "a\\u{2065}b\\u{fff0}c\\u{fff8}d\\u{e0000}e\\u{17b4}f"
        );
        assert_eq!(
            bounded_message_title("\u{fe0f}Safe \u{e0100}"),
            "\\u{fe0f}Safe \\u{e0100}"
        );
        // Mongolian free variation selectors stay after a Mongolian
        // letter and escape elsewhere.
        assert_eq!(
            bounded_title_path_line("\u{1820}\u{180b}"),
            "\u{1820}\u{180b}"
        );
        assert_eq!(bounded_title_path_line("a\u{180b}"), "a\\u{180b}");
    }

    #[test]
    fn joining_zwj_zwnj_survive_title_renderings() {
        // Emoji ZWJ sequence, Indic conjunct and Persian ZWNJ in a
        // file name render as written in the window title instead
        // of decomposing; isolated/space-flanked joiners and the
        // zero-width space/word joiner escape. Tradeoff: a joiner
        // in joining context is spelling, not hiding, so it is not
        // escaped even though in some fonts a Latin `a\u{200d}b`
        // may look like `ab` — escaping it would decompose every
        // emoji sequence and complex-script name in the title;
        // the notice rendering below escapes every joiner where
        // exact distinction matters.
        let family = "/tmp/\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}.mcr";
        assert_eq!(bounded_title_path_line(family), family);
        let indic = "/tmp/\u{915}\u{94d}\u{200d}\u{937}.mcr";
        assert_eq!(bounded_title_path_line(indic), indic);
        let persian = "/tmp/\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}.mcr";
        assert_eq!(bounded_title_path_line(persian), persian);
        assert_eq!(
            bounded_title_path_line("/tmp/a \u{200d} b\u{200b}c\u{2060}.mcr"),
            "/tmp/a \\u{200d} b\\u{200b}c\\u{2060}.mcr"
        );
        // The notice rendering still escapes every joiner, so two
        // names differing only by one stay visibly distinct there.
        assert_eq!(
            bounded_display_line("\u{1f468}\u{200d}\u{1f469}"),
            "\u{1f468}\\u{200d}\u{1f469}"
        );
    }

    #[test]
    fn bounded_message_title_escapes_invisible_format() {
        // A macro-authored caption cannot hide zero-width chars in
        // or bidi-reorder its own title bar, and a caption
        // differing from a plain one only by an isolated
        // zero-width char stays visibly distinct from it, like
        // the window-title path; controls flatten as before and
        // ordinary/RTL/emoji captions render as written.
        assert_eq!(
            bounded_message_title("Safe\u{200b}\u{202e}txt\u{00ad}\u{feff}\u{2066}x"),
            "Safe\\u{200b}\\u{202e}txt\\u{ad}\\u{feff}\\u{2066}x"
        );
        assert_ne!(
            bounded_message_title("safe\u{200b}"),
            bounded_message_title("safe")
        );
        assert_eq!(bounded_message_title("a\nb\u{1b}c"), "a b c");
        let family = "\u{1f468}\u{200d}\u{1f469} \u{645}\u{631}\u{62d}\u{628}\u{627}";
        assert_eq!(bounded_message_title(family), family);
        assert_eq!(bounded_message_title("a \u{200d} b"), "a \\u{200d} b");
        // Long titles still middle-elide within the cap, and the
        // cap bounds the escaped form of an invisible-only title.
        let shown = bounded_message_title(&"\u{200b}".repeat(256));
        // At most the cap: the tail cut skips a whole escape
        // rather than splitting one to fill the cap exactly.
        assert!(
            shown.chars().count() <= MAX_MESSAGE_TITLE_CHARS,
            "{shown:?}"
        );
        let long = format!("head\u{202e}{}tail", "t".repeat(1000));
        let title = bounded_message_title(&long);
        assert!(
            title.chars().count() <= MAX_MESSAGE_TITLE_CHARS,
            "{title:?}"
        );
        assert!(title.starts_with("head"), "{title:?}");
        assert!(title.ends_with("tail"), "{title:?}");
        assert!(!title.contains('\u{202e}'), "{title:?}");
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
        // ESC, bidi and isolated zero-width chars all render
        // escaped in the shown text, so a name inside the warning
        // cannot impersonate the plain name. A second warning
        // differing only by a zero-width char still dedups on the
        // internal stripped key instead of stacking a second
        // dialog.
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
            texts[0].contains("\\u{200b}evil\\nWarning: fake\\r\\t\\u{1b}[31m\\u{202e}\\u{2060}x"),
            "{:?}",
            texts[0]
        );
        assert!(
            !texts[0].contains(['\u{200b}', '\u{2060}']),
            "{:?}",
            texts[0]
        );
        // The dedup is order-independent: the plain warning shown
        // first also suppresses its zero-width twin, and a joining
        // ZWJ stays as written in the shown text.
        let mut seen = std::collections::HashSet::new();
        let texts = backend_warning_dialog_texts(
            vec![
                "lost \u{1f468}\u{200d}\u{1f469}".to_string(),
                "lost \u{1f468}\u{200d}\u{1f469}\u{200b}".to_string(),
            ],
            &mut seen,
        );
        assert_eq!(texts, vec!["lost \u{1f468}\u{200d}\u{1f469}"]);
        // An extreme-length warning is elided to the shared line
        // bound instead of handing the dialog an unbounded body,
        // and empty/whitespace/zero-width-only warnings show no
        // dialog at all.
        let texts = backend_warning_dialog_texts(
            vec![
                "w".repeat(5000),
                String::new(),
                "  \t ".to_string(),
                "\u{200b}\u{2060}".to_string(),
            ],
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
