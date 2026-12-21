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

/// Most chars one rendered display line may carry (see
/// [`bounded_display_line`]).
const MAX_DISPLAY_LINE_CHARS: usize = 384;

/// Invisible format chars with no legitimate standalone rendering:
/// bidi controls/marks, zero-width space/joiners, the word joiner
/// and invisible operators (including the unassigned U+2065 gap),
/// deprecated format chars, interlinear annotation anchors and
/// the unassigned specials before them, the combining grapheme
/// joiner, the Mongolian vowel separator, the Khmer inherent
/// vowels, the language tag and the unassigned tag/variation-
/// selector plane around the assigned chars, the soft hyphen and
/// a BOM. Verbatim in a shown name/title they can hide inside it
/// or visually reorder it, so the bounded renderings below escape
/// or drop every one. ZWNJ/ZWJ are in the set, but the title
/// renderings keep them in joining context (see
/// [`strip_zero_width`]) so emoji sequences and complex-script
/// names still render as written. Chars that are blank only
/// outside their script context (tag chars in a flag sequence,
/// Hangul fillers, the braille blank, variation selectors) are
/// handled by [`escapes_in_context`] instead.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e001f}'
            | '\u{e0080}'..='\u{e00ff}'
            | '\u{e01f0}'..='\u{e0fff}'
    )
}

/// A ZWNJ/ZWJ between two graphic chars is doing real joining work
/// (an emoji ZWJ sequence, an Indic conjunct, a Persian/Arabic-script
/// word) and must survive a title rendering; isolated or
/// space-flanked it only hides. `prev`/`next` are the neighbouring
/// chars in the original text, when known.
fn is_joining_context(prev: Option<char>, next: Option<char>) -> bool {
    matches!((prev, next), (Some(a), Some(b))
        if !a.is_whitespace() && !a.is_control()
            && !b.is_whitespace() && !b.is_control())
}

/// Base of an emoji tag sequence (subdivision flags): the black
/// flag followed by tag letters/digits and a cancel tag. That is
/// the one legitimate rendering of tag chars; anywhere else they
/// are invisible hidden text.
const FLAG_BASE: char = '\u{1f3f4}';
const TAG_CANCEL: char = '\u{e007f}';
/// Longest tag run kept as a flag sequence; real subdivision
/// codes are a handful of letters, so a longer run is hidden
/// text wearing a flag base.
const MAX_FLAG_TAG_CHARS: usize = 16;

fn is_tag_char(c: char) -> bool {
    matches!(c, '\u{e0020}'..='\u{e007f}')
}

/// Tag letters/digits that may form a subdivision code.
fn is_flag_tag_char(c: char) -> bool {
    matches!(c, '\u{e0030}'..='\u{e0039}' | '\u{e0061}'..='\u{e007a}')
}

fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

fn is_hangul_filler(c: char) -> bool {
    matches!(c, '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}')
}

/// A Hangul jamo/syllable letter (not a filler): a filler beside
/// one is a jamo placeholder, elsewhere it is a blank glyph that
/// impersonates a space or an empty name.
fn is_hangul_letter(c: char) -> bool {
    !is_hangul_filler(c)
        && matches!(
            c,
            '\u{1100}'..='\u{11ff}'
                | '\u{3130}'..='\u{318f}'
                | '\u{a960}'..='\u{a97f}'
                | '\u{ac00}'..='\u{d7ff}'
                | '\u{ffa1}'..='\u{ffdc}'
        )
}

fn is_braille_pattern(c: char) -> bool {
    matches!(c, '\u{2801}'..='\u{28ff}')
}

fn is_hieroglyph(c: char) -> bool {
    matches!(c, '\u{13000}'..='\u{1342f}' | '\u{13460}'..='\u{143ff}')
}

/// Blank/format chars that render as written only inside their
/// own script: Hangul fillers, the braille blank, Egyptian
/// hieroglyph blanks and format controls, shorthand and musical
/// format controls, variation selectors (including the Mongolian
/// free variation selectors) and tag chars. Outside that context
/// each is invisible or a blank glyph, so a shown name carrying
/// one could look empty or impersonate the plain name.
fn is_contextual_blank(c: char) -> bool {
    is_tag_char(c)
        || is_variation_selector(c)
        || is_hangul_filler(c)
        || matches!(
            c,
            '\u{180b}'..='\u{180d}'
                | '\u{180f}'
                | '\u{2800}'
                | '\u{13430}'..='\u{13442}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
        )
}

/// Whether `c` must escape (bounded lines) or drop (message
/// titles) given its neighbours in the original text. Tag chars
/// always escape here; the renderings exempt a well-formed flag
/// tag sequence before consulting this. `keep_joining` is the
/// title/label ZWNJ/ZWJ exemption; the notice rendering escapes
/// joiners so names differing only by one stay distinct there,
/// but script-context blanks render as written on both, since
/// their blank width is part of the script's spelling.
fn escapes_in_context(c: char, prev: Option<char>, next: Option<char>, keep_joining: bool) -> bool {
    if keep_joining && matches!(c, '\u{200c}' | '\u{200d}') && is_joining_context(prev, next) {
        return false;
    }
    if is_invisible_format(c) || is_tag_char(c) {
        return true;
    }
    let beside = |pred: fn(char) -> bool| prev.is_some_and(pred) || next.is_some_and(pred);
    match c {
        // A variation selector after a graphic base selects a
        // glyph form (emoji presentation, a CJK variant); stray,
        // space-flanked or doubled it only hides.
        c if is_variation_selector(c) => !prev.is_some_and(|p| {
            !p.is_whitespace()
                && !p.is_control()
                && !is_invisible_format(p)
                && !is_contextual_blank(p)
        }),
        // Mongolian free variation selectors select a letter form
        // only after a Mongolian letter.
        '\u{180b}'..='\u{180d}' | '\u{180f}' => {
            !prev.is_some_and(|p| matches!(p, '\u{1820}'..='\u{18aa}'))
        }
        c if is_hangul_filler(c) => !beside(is_hangul_letter),
        // Braille word spacing between braille cells; a blank
        // glyph impersonating a space anywhere else.
        '\u{2800}' => !beside(is_braille_pattern),
        // Egyptian blanks/format controls join hieroglyphs.
        '\u{13430}'..='\u{13442}' => {
            !beside(|p| is_hieroglyph(p) || matches!(p, '\u{13430}'..='\u{13442}'))
        }
        '\u{1bca0}'..='\u{1bca3}' => {
            !beside(|p| matches!(p, '\u{1bc00}'..='\u{1bc9f}' | '\u{1bca0}'..='\u{1bca3}'))
        }
        '\u{1d173}'..='\u{1d17a}' => !beside(|p| {
            matches!(
                p,
                '\u{1d100}'..='\u{1d172}' | '\u{1d17b}'..='\u{1d1ff}'
                    | '\u{1d173}'..='\u{1d17a}'
            )
        }),
        _ => false,
    }
}

/// Render untrusted display text (a stored macro path, a dropped
/// file name, or an error string that embeds one) as one bounded
/// escaped line for a dialog body or log line: verbatim, a
/// newline/control/bidi char in the name could forge extra
/// dialog lines or visually reorder its own message, and an
/// extreme-length path could hand the dialog an unbounded body.
/// Newline/CR/tab render as `\n`/`\r`/`\t`; other controls,
/// line/paragraph separators, bidi controls, zero-width format
/// chars, the soft hyphen, tag chars outside a flag sequence,
/// and blank placeholders outside their script (Hangul fillers,
/// the braille blank, stray variation selectors) render as
/// `\u{...}` — escaping rather than dropping keeps two names
/// that differ only by an invisible char visibly distinct, and a
/// name of nothing but blank placeholders stays visibly
/// non-empty. An over-long line is elided in the middle — head
/// and tail (where a path's file name sits) survive, marked with
/// an ellipsis — so the result is at most
/// [`MAX_DISPLAY_LINE_CHARS`] chars however long the input.
/// Ordinary text (combining marks, RTL-script letters, emoji
/// including flag tag sequences, variation selectors after a
/// base, braille/Hangul spelling) renders exactly as before.
pub fn bounded_display_line(text: &str) -> String {
    bounded_display_line_inner(text, false)
}

/// [`bounded_display_line`] for title/label surfaces, where a
/// ZWNJ/ZWJ in joining context renders as written (emoji sequence,
/// complex-script word) instead of escaping; every other invisible
/// format char still escapes, and an isolated joiner still does.
pub(crate) fn bounded_joining_display_line(text: &str) -> String {
    bounded_display_line_inner(text, true)
}

fn bounded_display_line_inner(text: &str, keep_joining: bool) -> String {
    // Retain only a bounded prefix plus a bounded tail ring, so
    // even rendering an extreme-length value allocates bounded
    // memory — escaping must not first materialize the unbounded
    // escaped string it exists to bound.
    const HEAD_CHARS: usize = 255;
    const TAIL_CHARS: usize = MAX_DISPLAY_LINE_CHARS - HEAD_CHARS - 1;
    let mut prefix = String::new();
    let mut prefix_chars = 0_usize;
    let mut tail: std::collections::VecDeque<char> = std::collections::VecDeque::new();
    let mut total_chars = 0_usize;
    let mut push_rendered = |rendered: &str| {
        for c in rendered.chars() {
            total_chars += 1;
            if prefix_chars < MAX_DISPLAY_LINE_CHARS {
                prefix.push(c);
                prefix_chars += 1;
            }
            tail.push_back(c);
            if tail.len() > TAIL_CHARS {
                tail.pop_front();
            }
        }
    };
    let mut chars = text.chars().peekable();
    let mut prev = None;
    // Tag letters/digits collected after a flag base, not yet
    // emitted: they render as written only if a cancel tag closes
    // the sequence, otherwise they are hidden text and escape.
    // The buffer is bounded by MAX_FLAG_TAG_CHARS.
    let mut pending_flag_tags: Option<Vec<char>> = None;
    while let Some(c) = chars.next() {
        if let Some(pending) = &mut pending_flag_tags {
            if is_flag_tag_char(c) && pending.len() < MAX_FLAG_TAG_CHARS {
                pending.push(c);
                prev = Some(c);
                continue;
            }
            let pending = pending_flag_tags.take().unwrap_or_default();
            if c == TAG_CANCEL && !pending.is_empty() {
                for tag in pending {
                    let mut buf = [0_u8; 4];
                    push_rendered(tag.encode_utf8(&mut buf));
                }
                let mut buf = [0_u8; 4];
                push_rendered(c.encode_utf8(&mut buf));
                prev = Some(c);
                continue;
            }
            for tag in pending {
                push_rendered(&format!("\\u{{{:x}}}", tag as u32));
            }
            // Fall through: `c` itself still renders below, with
            // `prev` naming the last tag char (or the flag base).
        }
        if c == FLAG_BASE {
            let mut buf = [0_u8; 4];
            push_rendered(c.encode_utf8(&mut buf));
            pending_flag_tags = Some(Vec::new());
            prev = Some(c);
            continue;
        }
        let escape =
            c.is_control() || escapes_in_context(c, prev, chars.peek().copied(), keep_joining);
        prev = Some(c);
        match c {
            '\n' => push_rendered("\\n"),
            '\r' => push_rendered("\\r"),
            '\t' => push_rendered("\\t"),
            c if escape => {
                push_rendered(&format!("\\u{{{:x}}}", c as u32));
            }
            c => {
                let mut buf = [0_u8; 4];
                push_rendered(c.encode_utf8(&mut buf));
            }
        }
    }
    if let Some(pending) = pending_flag_tags {
        for tag in pending {
            push_rendered(&format!("\\u{{{:x}}}", tag as u32));
        }
    }
    if total_chars <= MAX_DISPLAY_LINE_CHARS {
        return prefix;
    }
    let head: String = prefix.chars().take(HEAD_CHARS).collect();
    let tail: String = tail.into_iter().collect();
    format!("{head}\u{2026}{tail}")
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
        Some((idx, _)) => format!(
            "{}\n\u{2026} (truncated)",
            text[..idx].trim_end_matches(['\r', '\n'])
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
/// braille blank, stray variation selectors) drop, so a
/// macro-authored caption cannot hide inside, visually reorder,
/// or impersonate a space in its own title; a ZWNJ/ZWJ in
/// joining context stays, so emoji and complex-script captions
/// render as written, and RTL-script letters are untouched.
/// Head and tail scans are bounded; the middle is never walked.
pub(crate) fn bounded_message_title(title: &str) -> String {
    fn render(chars: &[char]) -> String {
        // Tag chars survive only as a well-formed flag sequence
        // (flag base, tag letters/digits, cancel tag); any other
        // tag run is hidden text and drops like the rest.
        let mut keep_tag = vec![false; chars.len()];
        for (i, &c) in chars.iter().enumerate() {
            if c != FLAG_BASE {
                continue;
            }
            let mut j = i + 1;
            while j < chars.len() && j - i - 1 < MAX_FLAG_TAG_CHARS && is_flag_tag_char(chars[j]) {
                j += 1;
            }
            if j > i + 1 && j < chars.len() && chars[j] == TAG_CANCEL {
                keep_tag[i + 1..=j].fill(true);
            }
        }
        let mut out = String::new();
        for (i, &c) in chars.iter().enumerate() {
            if c.is_control() {
                out.push(' ');
            } else if !keep_tag[i]
                && escapes_in_context(
                    c,
                    i.checked_sub(1).map(|j| chars[j]),
                    chars.get(i + 1).copied(),
                    true,
                )
            {
                // Dropped: invisible or blank in the title bar
                // either way, and keeping it could only reorder,
                // hide, or impersonate a space.
            } else {
                out.push(c);
            }
        }
        out
    }
    if title.char_indices().nth(MAX_MESSAGE_TITLE_CHARS).is_none() {
        return render(&title.chars().collect::<Vec<_>>());
    }
    const HEAD_CHARS: usize = 192;
    const TAIL_CHARS: usize = MAX_MESSAGE_TITLE_CHARS - HEAD_CHARS - 1;
    let head: Vec<char> = title.chars().take(HEAD_CHARS).collect();
    let mut tail: Vec<char> = title.chars().rev().take(TAIL_CHARS).collect();
    tail.reverse();
    format!("{}\u{2026}{}", render(&head), render(&tail))
}

/// Drop zero-width format chars instead of escaping them like
/// [`bounded_display_line`] does, so they neither hide inside nor
/// clutter shown text on the surfaces that use this. A ZWNJ/ZWJ in
/// joining context stays: dropping it would break the emoji
/// sequence / complex-script word it joins, and the notice
/// renderings (which escape it) are where two names differing
/// only by an invisible char must stay visibly distinct.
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
/// title and the custom caption share it): the same bounded
/// escaped line as dialog bodies, plus zero-width chars dropped.
/// Verbatim, a newline/control/bidi char in the name could forge
/// or visually reorder the title, a zero-width char could hide
/// inside it, and an extreme-length path could hand the titlebar
/// and taskbar an unbounded string. An ordinary path renders
/// exactly as before; the stored path itself is untouched.
pub fn bounded_title_path_line(path: &str) -> String {
    bounded_joining_display_line(&strip_zero_width(path))
}

/// Dialog texts for one drain of backend warnings. A warning can
/// embed untrusted text (a window title, a stored path, an OS error
/// string), so each renders as one bounded escaped line via
/// [`bounded_display_line`] — verbatim, a newline/control/bidi char
/// could forge extra dialog lines or reorder its own message, and
/// an extreme-length warning would hand the dialog (and, in the
/// recorder, the status line) an unbounded body. Zero-width format
/// chars are dropped first (rather than escaped) so they cannot
/// hide inside the shown text. Ordinary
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
        let line = bounded_joining_display_line(&stripped);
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
        // space-separated plain name. Labels/notices escape them;
        // message titles drop them like the other invisible set.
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
            "Safetxt"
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
        // selectors only hide, so they escape/drop. The unassigned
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
        assert_eq!(bounded_message_title("\u{fe0f}Safe \u{e0100}"), "Safe ");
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
        // zero-width space/word joiner still drop.
        let family = "/tmp/\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}.mcr";
        assert_eq!(bounded_title_path_line(family), family);
        let indic = "/tmp/\u{915}\u{94d}\u{200d}\u{937}.mcr";
        assert_eq!(bounded_title_path_line(indic), indic);
        let persian = "/tmp/\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}.mcr";
        assert_eq!(bounded_title_path_line(persian), persian);
        assert_eq!(
            bounded_title_path_line("/tmp/a \u{200d} b\u{200b}c\u{2060}.mcr"),
            "/tmp/a  bc.mcr"
        );
        // The notice rendering still escapes every joiner, so two
        // names differing only by one stay visibly distinct there.
        assert_eq!(
            bounded_display_line("\u{1f468}\u{200d}\u{1f469}"),
            "\u{1f468}\\u{200d}\u{1f469}"
        );
    }

    #[test]
    fn bounded_message_title_drops_invisible_format() {
        // A macro-authored caption cannot hide zero-width chars in
        // or bidi-reorder its own title bar; controls flatten as
        // before and ordinary/RTL/emoji captions render as written.
        assert_eq!(
            bounded_message_title("Safe\u{200b}\u{202e}txt\u{00ad}\u{feff}\u{2066}x"),
            "Safetxtx"
        );
        assert_eq!(bounded_message_title("a\nb\u{1b}c"), "a b c");
        let family = "\u{1f468}\u{200d}\u{1f469} \u{645}\u{631}\u{62d}\u{628}\u{627}";
        assert_eq!(bounded_message_title(family), family);
        assert_eq!(bounded_message_title("a \u{200d} b"), "a  b");
        // Long titles still middle-elide within the cap after the
        // invisible chars drop.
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
