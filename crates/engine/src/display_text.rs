//! Shared rendering of untrusted text as one bounded display
//! line, used by the engine warning line, the app CLI/prompt
//! line and the UI dialog/title lines. Those surfaces used to
//! carry twin copies whose invisible-character sets drifted
//! apart; the classification lives here once so a name or
//! subject renders the same way on every surface. Callers keep
//! using the verbatim values — everything here is display only,
//! and deliberately multi-line or macro-authored text (message
//! bodies, prompt text) is not routed through here.

/// Most chars one rendered display line may carry (see
/// [`bounded_display_line`]).
pub const MAX_DISPLAY_LINE_CHARS: usize = 384;

/// Invisible format chars with no legitimate standalone rendering:
/// bidi controls/marks, zero-width space/joiners, the word joiner
/// and invisible operators (including the unassigned U+2065 gap),
/// deprecated format chars, interlinear annotation anchors and
/// the unassigned specials before them, the combining grapheme
/// joiner, the Mongolian vowel separator, the Khmer inherent
/// vowels, the language tag and the unassigned tag/variation-
/// selector plane around the assigned chars, the soft hyphen and
/// a BOM. Verbatim in a shown name/title they can hide inside it
/// or visually reorder it, so the bounded renderings escape or
/// drop every one. ZWNJ/ZWJ are in the set, but the title/label
/// renderings keep them in joining context (see
/// [`escapes_in_context`]) so emoji sequences and complex-script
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
pub fn is_joining_context(prev: Option<char>, next: Option<char>) -> bool {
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
/// titles, the registered-user display) given its neighbours in
/// the original text. Tag chars always escape here; the
/// renderings exempt a well-formed flag tag sequence before
/// consulting this (see [`flag_tag_keep_mask`]). `keep_joining`
/// is the title/label ZWNJ/ZWJ exemption; the notice rendering
/// escapes joiners so names differing only by one stay distinct
/// there, but script-context blanks render as written on both,
/// since their blank width is part of the script's spelling.
pub fn escapes_in_context(
    c: char,
    prev: Option<char>,
    next: Option<char>,
    keep_joining: bool,
) -> bool {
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

/// Which chars of `chars` belong to a well-formed subdivision-
/// flag tag sequence (flag base, tag letters/digits, cancel
/// tag) and so render as written; any other tag run is hidden
/// text and escapes/drops like the rest of the invisible set.
/// For renderings that walk a collected char slice (message
/// titles, the registered-user display); [`bounded_display_line`]
/// applies the same rule streaming.
pub fn flag_tag_keep_mask(chars: &[char]) -> Vec<bool> {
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
    keep_tag
}

/// How [`bounded_display_line`] treats zero-width format chars;
/// every other invisible/contextual-blank char escapes in all
/// modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedLineMode {
    /// Escape every invisible char, joiners included, so two
    /// names differing only by one stay visibly distinct
    /// (dialog/notice bodies, the engine warning line).
    EscapeInvisible,
    /// A ZWNJ/ZWJ in joining context renders as written (emoji
    /// sequence, complex-script word); an isolated joiner and
    /// every other invisible char still escape (title/label
    /// surfaces).
    KeepJoining,
    /// Drop the zero-width space and word joiner, keep a
    /// ZWNJ/ZWJ in joining context and drop an isolated one,
    /// escape the rest (the app CLI/prompt line, where a dropped
    /// zero-width char cannot hide inside the shown text and a
    /// joining one must not decompose the word it joins).
    DropZeroWidth,
}

/// Render untrusted display text (a stored macro path, a dropped
/// file name, a warning subject, or an error string that embeds
/// one) as one bounded escaped line for a dialog body, prompt or
/// log line: verbatim, a newline/control/bidi char in the name
/// could forge extra lines or visually reorder its own message,
/// and an extreme-length value could hand the surface an
/// unbounded body. Newline/CR/tab render as `\n`/`\r`/`\t`;
/// other controls, line/paragraph separators, bidi controls,
/// zero-width format chars (per `mode`), the soft hyphen, tag
/// chars outside a flag sequence, and blank placeholders outside
/// their script (Hangul fillers, the braille blank, stray
/// variation selectors) render as `\u{...}` — escaping rather
/// than dropping keeps two names that differ only by an
/// invisible char visibly distinct, and a name of nothing but
/// blank placeholders stays visibly non-empty. An over-long line
/// is elided in the middle — head and tail (where a path's file
/// name sits) survive, marked with an ellipsis — so the result
/// is at most [`MAX_DISPLAY_LINE_CHARS`] chars however long the
/// input. Ordinary text (combining marks, RTL-script letters,
/// emoji including flag tag sequences, variation selectors after
/// a base, braille/Hangul spelling) renders exactly as before.
pub fn bounded_display_line(text: &str, mode: BoundedLineMode) -> String {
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
        let next = chars.peek().copied();
        let drop = mode == BoundedLineMode::DropZeroWidth
            && (matches!(c, '\u{200b}' | '\u{2060}')
                || (matches!(c, '\u{200c}' | '\u{200d}') && !is_joining_context(prev, next)));
        let escape = c.is_control()
            || escapes_in_context(c, prev, next, mode != BoundedLineMode::EscapeInvisible);
        prev = Some(c);
        if drop {
            continue;
        }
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

#[cfg(test)]
mod tests {
    use super::BoundedLineMode::*;
    use super::*;

    #[test]
    fn modes_differ_only_on_zero_width_and_joiners() {
        // Notice/warning mode escapes every joiner so names
        // differing only by one stay distinct; label mode keeps
        // a joining ZWJ/ZWNJ as written; the app line drops the
        // zero-width space/word joiner and an isolated joiner
        // but keeps a joining one, so an emoji sequence or a
        // Persian word in a path does not decompose.
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(
            bounded_display_line(family, EscapeInvisible),
            "\u{1f468}\\u{200d}\u{1f469}"
        );
        assert_eq!(bounded_display_line(family, KeepJoining), family);
        assert_eq!(bounded_display_line(family, DropZeroWidth), family);
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}";
        assert_eq!(bounded_display_line(persian, DropZeroWidth), persian);
        assert_eq!(
            bounded_display_line("a\u{200b}b\u{2060}c \u{200d} d", DropZeroWidth),
            "abc  d"
        );
        assert_eq!(
            bounded_display_line("a\u{200b}b", KeepJoining),
            "a\\u{200b}b"
        );
    }

    #[test]
    fn tag_filler_blank_and_stray_selector_escape_in_every_mode() {
        // Tag chars, Hangul fillers, the braille blank, stray
        // variation selectors and the remaining default-
        // ignorables render blank/invisible outside their script
        // context, so they escape on every bounded surface; the
        // same chars in context (flag sequence, braille spacing,
        // Hangul jamo placeholder, selector after a base) render
        // as written.
        for mode in [EscapeInvisible, KeepJoining, DropZeroWidth] {
            assert_eq!(
                bounded_display_line(
                    "safe\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{fff0}\u{17b4}\u{00ad}",
                    mode
                ),
                "safe\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{fff0}\\u{17b4}\\u{ad}",
                "{mode:?}"
            );
            let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
            assert_eq!(bounded_display_line(england, mode), england, "{mode:?}");
            let braille = "\u{2801}\u{2800}\u{2803}";
            assert_eq!(bounded_display_line(braille, mode), braille, "{mode:?}");
            let hangul = "\u{115f}\u{1161} \u{3131}\u{3164}";
            assert_eq!(bounded_display_line(hangul, mode), hangul, "{mode:?}");
            let selector = "\u{2764}\u{fe0f} \u{845b}\u{e0100}";
            assert_eq!(bounded_display_line(selector, mode), selector, "{mode:?}");
            // An unterminated tag run after the flag base is
            // hidden text, not a flag.
            assert_eq!(
                bounded_display_line("\u{1f3f4}\u{e0067}\u{e0062}x", mode),
                "\u{1f3f4}\\u{e0067}\\u{e0062}x",
                "{mode:?}"
            );
        }
    }

    #[test]
    fn bounded_line_elides_and_keeps_ordinary_text() {
        assert_eq!(
            bounded_display_line("café (2).txt", EscapeInvisible),
            "café (2).txt"
        );
        let long = format!("start{}end", "x".repeat(100_000));
        let line = bounded_display_line(&long, DropZeroWidth);
        assert_eq!(line.chars().count(), MAX_DISPLAY_LINE_CHARS);
        assert!(line.starts_with("start") && line.ends_with("end"), "{line}");
    }
}
