//! Shared rendering of untrusted text as bounded display text,
//! used by the engine warning line, the app CLI/prompt line and
//! title, and the UI dialog/title lines and fallback prompt.
//! Those surfaces used to carry twin copies whose
//! invisible-character sets drifted apart; the classification
//! lives here once so a name or subject renders the same way on
//! every surface. Callers keep using the verbatim values —
//! everything here is display only. Deliberately multi-line
//! text goes through [`bounded_display_text`] only where the
//! surface already bounds and escapes it (the fallback prompt);
//! editable and stored text is never routed through here.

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
/// or visually reorder it, so the bounded renderings escape
/// every one. ZWNJ/ZWJ are in the set, but the title/label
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

/// The full invisible/blank-placeholder union, with no script
/// context: every invisible format char plus every contextual
/// blank. For a value whose alphabet has no script spelling at
/// all — a serial key, where no base64 char takes a variation
/// selector, joins with a ZWJ, or sits beside a Hangul filler —
/// each of these is a paste artifact wherever it lands, so the
/// serial cleanup drops the union unconditionally instead of
/// consulting [`escapes_in_context`]. Display renderings keep
/// using the context-aware rule so script spelling survives.
pub(crate) fn is_invisible_or_contextual_blank(c: char) -> bool {
    is_invisible_format(c) || is_contextual_blank(c)
}

/// Whether `c` must escape on a display rendering given its
/// neighbours in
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
/// text and escapes like the rest of the invisible set.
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

/// How [`bounded_display_line`] treats joining ZWNJ/ZWJ;
/// isolated zero-width chars and every other
/// invisible/contextual-blank char escape in all modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedLineMode {
    /// Escape every invisible char, joiners included, so two
    /// names differing only by one stay visibly distinct
    /// (dialog/notice bodies, the engine warning line).
    EscapeInvisible,
    /// A ZWNJ/ZWJ in joining context renders as written (emoji
    /// sequence, complex-script word); an isolated joiner and
    /// every other invisible char still escape (title/label
    /// surfaces and the app CLI/prompt line, where a name
    /// differing from a plain one only by an isolated
    /// zero-width char must not impersonate it, and a joining
    /// one must not decompose the word it joins).
    KeepJoining,
}

/// End (exclusive, in chars) of the rendered escape starting at
/// `start`, when `chars[start..]` is one: `\u{...}` or the
/// two-char `\n`/`\r`/`\t`. A literal backslash sequence in the
/// original text is indistinguishable from a rendered escape and
/// is treated the same way, which only ever backs a cut off a
/// few chars earlier.
fn escape_end(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'\\') {
        return None;
    }
    match chars.get(start + 1) {
        Some('n' | 'r' | 't') => Some(start + 2),
        Some('u') if chars.get(start + 2) == Some(&'{') => {
            let mut end = start + 3;
            while end < chars.len() && end - start <= 9 && chars[end].is_ascii_hexdigit() {
                end += 1;
            }
            (end > start + 3 && chars.get(end) == Some(&'}')).then_some(end + 1)
        }
        _ => None,
    }
}

/// Start of the rendered escape a cut at `cut` would split, when
/// it lands strictly inside one. A partial escape (`\u{202e`
/// before an ellipsis) reads as literal text and no longer names
/// the char it escaped, so elision cuts back off to whole
/// escapes.
fn escape_start_before_cut(chars: &[char], cut: usize) -> Option<usize> {
    let mut i = 0;
    while i < cut {
        match escape_end(chars, i) {
            Some(end) => {
                if cut < end {
                    return Some(i);
                }
                i = end;
            }
            None => i += 1,
        }
    }
    None
}

/// Chars that only render attached to a preceding base: combining
/// marks (the common blocks), variation selectors, emoji skin-
/// tone modifiers, tag chars and the keycap mark. Grapheme
/// segmentation already keeps these with their base; this set is
/// the guard for a tail slice that begins mid-cluster because the
/// cluster ran past the retained slack, where segmentation of the
/// slice alone would call the orphan run a cluster of its own.
fn is_orphan_extend(c: char) -> bool {
    is_variation_selector(c)
        || is_tag_char(c)
        || matches!(
            c,
            // Combining diacriticals and their supplements.
            '\u{0300}'..='\u{036f}'
                | '\u{0483}'..='\u{0489}'
                | '\u{1ab0}'..='\u{1aff}'
                | '\u{1dc0}'..='\u{1dff}'
                | '\u{20d0}'..='\u{20ff}'
                | '\u{fe20}'..='\u{fe2f}'
                // Hebrew, Arabic-script and Syriac marks.
                | '\u{0591}'..='\u{05bd}'
                | '\u{05bf}'
                | '\u{05c1}'..='\u{05c2}'
                | '\u{05c4}'..='\u{05c7}'
                | '\u{0610}'..='\u{061a}'
                | '\u{064b}'..='\u{065f}'
                | '\u{0670}'
                | '\u{06d6}'..='\u{06ed}'
                | '\u{0711}'
                | '\u{0730}'..='\u{074a}'
                | '\u{07a6}'..='\u{07b0}'
                | '\u{07eb}'..='\u{07f3}'
                | '\u{0816}'..='\u{082d}'
                | '\u{0859}'..='\u{085b}'
                | '\u{08e3}'..='\u{0902}'
                // Indic vowel signs / viramas (the common blocks).
                | '\u{093a}'..='\u{094d}'
                | '\u{0951}'..='\u{0957}'
                | '\u{0962}'..='\u{0963}'
                | '\u{0981}'
                | '\u{09bc}'
                | '\u{09c1}'..='\u{09cd}'
                | '\u{0a3c}'
                | '\u{0a41}'..='\u{0a4d}'
                | '\u{0abc}'
                | '\u{0ac1}'..='\u{0acd}'
                | '\u{0b3c}'..='\u{0b4d}'
                | '\u{0bcd}'
                | '\u{0c3e}'..='\u{0c4d}'
                | '\u{0ccc}'..='\u{0ccd}'
                | '\u{0d41}'..='\u{0d4d}'
                | '\u{0dca}'
                // Thai / Lao marks.
                | '\u{0e31}'
                | '\u{0e34}'..='\u{0e3a}'
                | '\u{0e47}'..='\u{0e4e}'
                | '\u{0eb1}'
                | '\u{0eb4}'..='\u{0ebc}'
                | '\u{0ec8}'..='\u{0ecd}'
                // Tibetan subjoined consonants and vowel signs.
                | '\u{0f71}'..='\u{0f84}'
                | '\u{0f86}'..='\u{0f87}'
                | '\u{0f8d}'..='\u{0fbc}'
                // Khmer inherent vowels and subscript consonants.
                | '\u{17b4}'..='\u{17d3}'
                | '\u{17dd}'
                // Mongolian free variation selectors.
                | '\u{180b}'..='\u{180d}'
                | '\u{180f}'
                // Emoji skin-tone modifiers.
                | '\u{1f3fb}'..='\u{1f3ff}'
        )
}

/// Grapheme-cluster boundary char counts of `text`, ascending,
/// including 0 and the total. `text` is always a bounded slice
/// (a retained head/tail window or an already-capped rendering),
/// never the unbounded input.
fn grapheme_boundaries(text: &str) -> Vec<usize> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut boundaries = vec![0];
    let mut count = 0;
    for cluster in text.graphemes(true) {
        count += cluster.chars().count();
        boundaries.push(count);
    }
    boundaries
}

/// Largest head length (in chars) within `budget` that ends on a
/// grapheme boundary and splits no rendered escape. `text` must
/// carry a little context past the budget (or be the whole
/// string) so a cluster straddling the budget is seen whole and
/// dropped whole — a combining sequence, ZWJ sequence,
/// regional-indicator pair or flag tag sequence never leaves
/// half of itself before the ellipsis. A head ending in a
/// joiner (a non-emoji ZWJ/ZWNJ cluster such as a Persian
/// syllable plus ZWNJ, whose boundary falls right after the
/// joiner) drops that cluster whole too: stripping only the
/// joiner would leave its base behind as half a cluster, and
/// keeping it would dangle the joiner against the ellipsis.
fn head_char_count(text: &str, budget: usize) -> usize {
    head_char_count_inner(text, budget, true)
}

/// [`head_char_count`] with the rendered-escape rule switchable:
/// verbatim text (an error line, captured stderr) carries no
/// rendered escapes, so a literal backslash sequence in it is
/// plain text and only the grapheme rules apply.
fn head_char_count_inner(text: &str, budget: usize, escape_aware: bool) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let boundaries = grapheme_boundaries(text);
    let mut cut = boundaries
        .iter()
        .copied()
        .filter(|&b| b <= budget)
        .last()
        .unwrap_or(0);
    loop {
        if escape_aware {
            if let Some(start) = escape_start_before_cut(&chars, cut) {
                cut = start;
                continue;
            }
        }
        if cut > 0 && matches!(chars[cut - 1], '\u{200c}' | '\u{200d}') {
            // Back off to the start of the joiner's cluster,
            // not just past the joiner itself.
            cut = boundaries
                .iter()
                .copied()
                .filter(|&b| b < cut)
                .last()
                .unwrap_or(0);
            continue;
        }
        // A flag base plus tag chars with no cancel tag is an
        // invisible partial flag; drop it whole. (Segmentation
        // normally keeps the sequence in one cluster, so this
        // only fires when the retained context ran out.)
        if cut > 0 && chars[cut - 1] != TAG_CANCEL {
            let mut i = cut;
            while i > 0 && is_tag_char(chars[i - 1]) {
                i -= 1;
            }
            if i < cut && i > 0 && chars[i - 1] == FLAG_BASE {
                cut = i - 1;
                continue;
            }
        }
        return cut;
    }
}

/// Char index where a tail of at most `budget` chars starts in
/// `text`: the first grapheme boundary at or after the naive
/// start, advanced past any rendered escape it would split, so
/// the tail never opens with an orphan combining mark, variation
/// selector, joiner or half a regional-indicator pair rendering
/// on the ellipsis. `text` carries slack before the naive start
/// for context; `whole` says `text` starts at the true string
/// start (only then is regional-indicator pairing at the slice
/// edge known rather than guessed).
fn tail_char_start(text: &str, budget: usize, whole: bool) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    if budget >= total {
        return 0;
    }
    let boundaries = grapheme_boundaries(text);
    let mut start = boundaries
        .iter()
        .copied()
        .find(|&b| b >= total - budget)
        .unwrap_or(total);
    loop {
        if start >= total {
            return total;
        }
        // Inside a rendered escape: skip the escape whole.
        let mut i = 0;
        let mut skipped = false;
        while i < start {
            match escape_end(&chars, i) {
                Some(end) => {
                    if start < end {
                        start = end;
                        skipped = true;
                        break;
                    }
                    i = end;
                }
                None => i += 1,
            }
        }
        if skipped {
            // The escape end may sit inside a cluster (a mark
            // attached to its closing brace); re-align.
            start = boundaries
                .iter()
                .copied()
                .find(|&b| b >= start)
                .unwrap_or(total);
            continue;
        }
        let c = chars[start];
        if matches!(c, '\u{200c}' | '\u{200d}') {
            // Orphan joiner: drop it, keep what it joined.
            start += 1;
            continue;
        }
        if is_orphan_extend(c) {
            // Orphan mark/selector/modifier/tag run: drop the
            // cluster it forms in this slice.
            start = boundaries
                .iter()
                .copied()
                .find(|&b| b > start)
                .unwrap_or(total);
            continue;
        }
        if !whole && matches!(c, '\u{1f1e6}'..='\u{1f1ff}') {
            // A regional-indicator run reaching the slice start
            // has unknown pairing parity (the run may continue
            // past the retained slack); dropping the tail's
            // leading indicators is the only cut that cannot
            // leave a boxed orphan letter.
            let mut i = start;
            while i > 0 && matches!(chars[i - 1], '\u{1f1e6}'..='\u{1f1ff}') {
                i -= 1;
            }
            if i == 0 {
                while start < total && matches!(chars[start], '\u{1f1e6}'..='\u{1f1ff}') {
                    start += 1;
                }
                continue;
            }
        }
        return start;
    }
}

/// Bound an already-rendered display string to `max_chars`:
/// verbatim when it fits, otherwise a grapheme/escape-safe head
/// plus an ellipsis, at most `max_chars` chars. For renderings
/// built outside this module (the registered-user display) that
/// share the escape form and so must share the cut rule.
pub fn bounded_rendered_prefix(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().take(max_chars + 1).count() <= max_chars {
        return text.to_string();
    }
    // Only the head window plus cut slack is segmented, however
    // long the rendered string is.
    let window: String = text.chars().take(max_chars + 64).collect();
    let head = head_char_count(&window, max_chars - 1);
    let mut out: String = window.chars().take(head).collect();
    out.push('\u{2026}');
    out
}

/// Longest verbatim prefix of `text` within `max_chars` chars
/// that ends on a grapheme boundary: a cluster straddling the
/// budget (a combining sequence, ZWJ sequence,
/// regional-indicator pair or flag tag sequence) drops whole
/// instead of leaving half of itself at the cut, and a head
/// ending in a joiner or a partial flag sequence drops that
/// cluster whole too. Text that fits is returned whole. Only
/// the head window plus cut slack is segmented, however long
/// `text` is.
pub(crate) fn grapheme_safe_prefix(text: &str, max_chars: usize) -> &str {
    let window_end = text
        .char_indices()
        .nth(max_chars.saturating_add(64))
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let window = &text[..window_end];
    if window.len() == text.len() && window.chars().count() <= max_chars {
        return text;
    }
    let head = head_char_count_inner(window, max_chars, false);
    let end = text
        .char_indices()
        .nth(head)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    &text[..end]
}

/// Byte-budget form of [`grapheme_safe_prefix`]: the longest
/// verbatim prefix within `max_bytes` bytes that ends on a
/// grapheme boundary. Text that fits is returned whole.
pub(crate) fn grapheme_safe_prefix_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    // Char budget fitting the byte cap, plus cut slack past it
    // so a cluster straddling the cap is segmented whole.
    let mut budget_chars = 0;
    let mut window_end = text.len();
    let mut slack = 0;
    for (idx, c) in text.char_indices() {
        if idx + c.len_utf8() <= max_bytes {
            budget_chars += 1;
        } else {
            slack += 1;
            if slack > 64 {
                window_end = idx;
                break;
            }
        }
    }
    let head = head_char_count_inner(&text[..window_end], budget_chars, false);
    let end = text
        .char_indices()
        .nth(head)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    &text[..end]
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
    // Extra tail context so the elision cut can be placed on a
    // grapheme boundary (and outside a rendered escape) instead
    // of at a raw char count: the tail window is segmented with
    // this slack before it, then trimmed to the tail budget.
    const TAIL_SLACK_CHARS: usize = 64;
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
            if tail.len() > TAIL_CHARS + TAIL_SLACK_CHARS {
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
        let escape = c.is_control()
            || escapes_in_context(c, prev, next, mode != BoundedLineMode::EscapeInvisible);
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
    // Cut on grapheme boundaries outside any rendered escape:
    // the retained prefix carries context past the head budget,
    // and the tail ring carries slack before the tail budget, so
    // neither side leaves half a cluster or half an escape
    // against the ellipsis. The result is at most the cap; a cut
    // that backs off a cluster/escape lands a few chars under it.
    let head_count = head_char_count(&prefix, HEAD_CHARS);
    let head: String = prefix.chars().take(head_count).collect();
    let tail_window: String = tail.into_iter().collect();
    let tail_start = tail_char_start(&tail_window, TAIL_CHARS, false);
    let tail: String = tail_window.chars().skip(tail_start).collect();
    format!("{head}\u{2026}{tail}")
}

/// Cut an over-cap rendered string to at most `max_chars` with a
/// trailing ellipsis marking the truncation. `next` is the
/// rendered piece that did not fit; it is context for the cut, so
/// a cluster straddling the cap (the pair/sequence whose second
/// half is `next`) drops whole instead of leaving its first half
/// against the ellipsis, and no rendered escape is split.
fn truncate_rendered(mut out: String, max_chars: usize, next: &str) -> String {
    let probe = format!("{out}{next}");
    let head = head_char_count(&probe, max_chars - 1);
    let end = out
        .char_indices()
        .nth(head)
        .map(|(idx, _)| idx)
        .unwrap_or(out.len());
    out.truncate(end);
    out.push('\u{2026}');
    out
}

/// Render untrusted display text bounded to `max_chars` rendered
/// chars, keeping the prefix and marking any cut with an
/// ellipsis. The invisible/blank-placeholder classification is
/// the shared one: controls, bidi/zero-width format chars, the
/// soft hyphen, tag chars outside a flag sequence and blank
/// placeholders outside their script render as `\u{...}`, while
/// a joining ZWNJ/ZWJ and script-context spelling (a flag tag
/// sequence, braille/Hangul blanks beside their script, a
/// variation selector after a base) render as written. With
/// `multiline`, real newlines, CRLF pairs and tabs stay; without
/// it they render escaped like the one-line surfaces. Escaping
/// and capping share one pass, so the cap bounds the escaped
/// form the surface actually lays out, and the scan stops at
/// the cap however long the input. Display only: the caller
/// keeps using the verbatim value.
pub fn bounded_display_text(text: &str, max_chars: usize, multiline: bool) -> String {
    if max_chars == 0 {
        return String::new();
    }
    // Append one rendered piece; `Some` is the finished truncated
    // string when the piece would pass the cap.
    fn push_piece(
        out: &mut String,
        out_chars: &mut usize,
        piece: &str,
        max_chars: usize,
    ) -> Option<String> {
        let piece_chars = piece.chars().count();
        if *out_chars + piece_chars > max_chars {
            return Some(truncate_rendered(std::mem::take(out), max_chars, piece));
        }
        out.push_str(piece);
        *out_chars += piece_chars;
        None
    }
    let mut out = String::new();
    let mut out_chars = 0_usize;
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
                for tag in pending.into_iter().chain(std::iter::once(c)) {
                    let mut buf = [0_u8; 4];
                    if let Some(done) = push_piece(
                        &mut out,
                        &mut out_chars,
                        tag.encode_utf8(&mut buf),
                        max_chars,
                    ) {
                        return done;
                    }
                }
                prev = Some(c);
                continue;
            }
            for tag in pending {
                if let Some(done) = push_piece(
                    &mut out,
                    &mut out_chars,
                    &format!("\\u{{{:x}}}", tag as u32),
                    max_chars,
                ) {
                    return done;
                }
            }
            // Fall through: `c` itself still renders below, with
            // `prev` naming the last tag char (or the flag base).
        }
        if c == FLAG_BASE {
            let mut buf = [0_u8; 4];
            if let Some(done) =
                push_piece(&mut out, &mut out_chars, c.encode_utf8(&mut buf), max_chars)
            {
                return done;
            }
            pending_flag_tags = Some(Vec::new());
            prev = Some(c);
            continue;
        }
        let next = chars.peek().copied();
        let piece: std::borrow::Cow<'_, str> = match c {
            '\n' if multiline => "\n".into(),
            '\n' => "\\n".into(),
            '\r' if multiline && next == Some('\n') => {
                chars.next();
                prev = Some('\n');
                "\r\n".into()
            }
            '\r' => "\\r".into(),
            '\t' if multiline => "\t".into(),
            '\t' => "\\t".into(),
            c if c.is_control() || escapes_in_context(c, prev, next, true) => {
                format!("\\u{{{:x}}}", c as u32).into()
            }
            c => {
                let mut buf = [0_u8; 4];
                c.encode_utf8(&mut buf).to_owned().into()
            }
        };
        if c != '\r' || !multiline || next != Some('\n') {
            prev = Some(c);
        }
        if let Some(done) = push_piece(&mut out, &mut out_chars, &piece, max_chars) {
            return done;
        }
    }
    if let Some(pending) = pending_flag_tags {
        for tag in pending {
            if let Some(done) = push_piece(
                &mut out,
                &mut out_chars,
                &format!("\\u{{{:x}}}", tag as u32),
                max_chars,
            ) {
                return done;
            }
        }
    }
    out
}

/// Render a title-bar caption bounded to `max_chars` rendered
/// chars: verbatim when short, otherwise middle-elided
/// (`head_chars` head, ellipsis, tail) so both ends survive.
/// Control characters flatten to spaces — a title bar shows one
/// line — and invisible format chars and blank placeholders
/// outside their script (the shared set: bidi/zero-width, the
/// soft hyphen, a BOM, tag chars outside a flag sequence, Hangul
/// fillers, the braille blank, stray variation selectors) escape
/// as `\u{...}`, like the window-title path and the fallback
/// prompt title already render them, so a caption differing from
/// a plain one only by an isolated zero-width char cannot
/// impersonate it in its own title bar; a joining ZWNJ/ZWJ and
/// script-context spelling render as written. The cap bounds
/// the escaped form the title bar actually lays out, so a
/// caption of nothing but invisible chars elides instead of
/// handing the bar an unbounded escape run. Head and tail scans
/// are bounded; the middle is never walked. Display only.
pub fn bounded_title_line(title: &str, max_chars: usize, head_chars: usize) -> String {
    fn render(chars: &[char]) -> String {
        // Tag chars survive only as a well-formed flag sequence
        // (flag base, tag letters/digits, cancel tag); any other
        // tag run is hidden text and escapes like the rest.
        let keep_tag = flag_tag_keep_mask(chars);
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
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            } else {
                out.push(c);
            }
        }
        out
    }
    if max_chars == 0 {
        return String::new();
    }
    let head_chars = head_chars.min(max_chars - 1);
    // Slack past each cut so it can be placed on a grapheme
    // boundary instead of a raw char count; the middle of a huge
    // caption is still never walked.
    const CUT_SLACK_CHARS: usize = 64;
    let rendered = if title.char_indices().nth(max_chars).is_none() {
        render(&title.chars().collect::<Vec<_>>())
    } else {
        let tail_chars = max_chars - head_chars - 1;
        let head_window: String = title.chars().take(head_chars + CUT_SLACK_CHARS).collect();
        let head_count = head_char_count(&head_window, head_chars);
        let head: Vec<char> = head_window.chars().take(head_count).collect();
        let mut tail_window: Vec<char> = title
            .chars()
            .rev()
            .take(tail_chars + CUT_SLACK_CHARS)
            .collect();
        tail_window.reverse();
        let tail_window: String = tail_window.into_iter().collect();
        // The window is the whole title only when it came up
        // short of the slack; otherwise its start is mid-title.
        let whole = tail_window.chars().count() < tail_chars + CUT_SLACK_CHARS;
        let tail_start = tail_char_start(&tail_window, tail_chars, whole);
        let tail: Vec<char> = tail_window.chars().skip(tail_start).collect();
        format!("{}\u{2026}{}", render(&head), render(&tail))
    };
    if rendered.chars().count() <= max_chars {
        return rendered;
    }
    // Escaping expanded the caption past the cap: elide the
    // rendered form in the middle, keeping the same head/tail
    // split, so the bound holds for the text actually shown.
    // The cuts land on grapheme boundaries outside any rendered
    // escape, so the result is at most the cap and may land a
    // few chars under it when a cluster/escape backs off.
    let tail_chars = max_chars - head_chars - 1;
    let head_count = head_char_count(&rendered, head_chars);
    let head: String = rendered.chars().take(head_count).collect();
    let tail_start = tail_char_start(&rendered, tail_chars, true);
    let tail: String = rendered.chars().skip(tail_start).collect();
    format!("{head}\u{2026}{tail}")
}

#[cfg(test)]
mod tests {
    use super::BoundedLineMode::*;
    use super::*;

    #[test]
    fn modes_differ_only_on_zero_width_and_joiners() {
        // Notice/warning mode escapes every joiner so names
        // differing only by one stay distinct; label/CLI mode
        // keeps a joining ZWJ/ZWNJ as written, so an emoji
        // sequence or a Persian word in a path does not
        // decompose, while an isolated zero-width char escapes
        // in both modes instead of dropping — a name differing
        // from a plain one only by such a char stays visibly
        // distinct on every bounded line.
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(
            bounded_display_line(family, EscapeInvisible),
            "\u{1f468}\\u{200d}\u{1f469}"
        );
        assert_eq!(bounded_display_line(family, KeepJoining), family);
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}";
        assert_eq!(bounded_display_line(persian, KeepJoining), persian);
        for mode in [EscapeInvisible, KeepJoining] {
            assert_eq!(
                bounded_display_line("a\u{200b}b\u{2060}c \u{200d} d\u{feff}e", mode),
                "a\\u{200b}b\\u{2060}c \\u{200d} d\\u{feff}e",
                "{mode:?}"
            );
        }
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
        for mode in [EscapeInvisible, KeepJoining] {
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
        let line = bounded_display_line(&long, KeepJoining);
        assert_eq!(line.chars().count(), MAX_DISPLAY_LINE_CHARS);
        assert!(line.starts_with("start") && line.ends_with("end"), "{line}");
    }

    #[test]
    fn bounded_text_escapes_invisible_and_keeps_script_context() {
        // The multiline/title rendering shares the bounded-line
        // set: tag chars, blank placeholders outside their
        // script, stray selectors, the soft hyphen and the
        // remaining default-ignorables escape, an isolated
        // joiner escapes, and script-context spelling (flag
        // sequence, braille spacing, Hangul filler, selector
        // after a base, joining ZWNJ/ZWJ) renders as written.
        assert_eq!(
            bounded_display_text(
                "safe\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{fff0}\u{17b4}\u{00ad} \u{200d} x",
                4096,
                true
            ),
            "safe\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{fff0}\\u{17b4}\\u{ad} \\u{200d} x"
        );
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        let context = format!(
            "{england} \u{2801}\u{2800}\u{2803} \u{3131}\u{3164} \u{2764}\u{fe0f} \u{645}\u{6cc}\u{200c}\u{62e} \u{1f468}\u{200d}\u{1f469}"
        );
        assert_eq!(bounded_display_text(&context, 4096, true), context);
        // An unterminated tag run after the flag base is hidden
        // text, not a flag, also at end of input.
        assert_eq!(
            bounded_display_text("\u{1f3f4}\u{e0067}\u{e0062}", 4096, true),
            "\u{1f3f4}\\u{e0067}\\u{e0062}"
        );
        // A body keeps real newlines, CRLF pairs and tabs; a
        // title escapes them. The cap bounds the escaped form
        // and marks the cut.
        assert_eq!(
            bounded_display_text("a\nb\r\n\tc\rd", 4096, true),
            "a\nb\r\n\tc\\rd"
        );
        assert_eq!(
            bounded_display_text("a\nb\r\n\tc", 4096, false),
            "a\\nb\\r\\n\\tc"
        );
        let capped = bounded_display_text(&"\u{202e}".repeat(1000), 64, true);
        // At most the cap: the cut backs off a whole escape
        // rather than splitting one to fill the cap exactly.
        assert!(capped.chars().count() <= 64, "{capped}");
        assert!(capped.ends_with('\u{2026}'), "{capped}");
        assert!(!capped.contains('\u{202e}'));
        assert_eq!(bounded_display_text("abc", 3, true), "abc");
        assert_eq!(bounded_display_text("abcd", 3, true), "ab\u{2026}");
    }

    #[test]
    fn bounded_renderings_pin_empty_zero_and_exact_cap() {
        // Empty input stays empty on every surface, a zero cap
        // renders nothing, and text exactly at a cap is verbatim
        // (no ellipsis) while one char past it elides to the cap.
        for mode in [EscapeInvisible, KeepJoining] {
            assert_eq!(bounded_display_line("", mode), "");
            let exact = "x".repeat(MAX_DISPLAY_LINE_CHARS);
            assert_eq!(bounded_display_line(&exact, mode), exact);
            let over = bounded_display_line(&format!("{exact}y"), mode);
            assert_eq!(over.chars().count(), MAX_DISPLAY_LINE_CHARS);
            assert!(over.contains('\u{2026}') && over.ends_with('y'), "{over}");
        }
        assert_eq!(bounded_display_text("", 64, true), "");
        assert_eq!(bounded_display_text("abc", 0, true), "");
        assert_eq!(bounded_display_text("a", 1, false), "a");
        assert_eq!(bounded_display_text("ab", 1, false), "\u{2026}");
        assert_eq!(bounded_title_line("", 96, 64), "");
        assert_eq!(bounded_title_line("abc", 0, 64), "");
        assert_eq!(bounded_title_line("abc", 3, 64), "abc");
        // A head split past the cap clamps instead of overflowing
        // the tail arithmetic.
        assert_eq!(bounded_title_line("abcdefgh", 5, 64), "abcd\u{2026}");
        assert_eq!(bounded_title_line("abcdefgh", 1, 64), "\u{2026}");
    }

    #[test]
    fn elision_never_splits_escape_or_grapheme_cluster() {
        // A cut must not land inside a rendered `\u{...}` escape:
        // the partial escape reads as literal text and no longer
        // names the char it escaped. The cap is a maximum, so a
        // cut that would split an escape or a grapheme cluster
        // backs off to the previous whole unit instead.
        let capped = bounded_display_text(&"\u{202e}".repeat(1000), 64, true);
        assert_eq!(capped, format!("{}\u{2026}", "\\u{202e}".repeat(7)));
        // Prefix truncation drops a regional-indicator pair, a
        // ZWJ sequence and a subdivision-flag tag sequence whole
        // rather than leaving one indicator, a trailing joiner or
        // invisible partial tag chars before the ellipsis.
        assert_eq!(
            bounded_display_text("ab\u{1f1fb}\u{1f1f3}cd", 4, true),
            "ab\u{2026}"
        );
        assert_eq!(
            bounded_display_text("a\u{1f468}\u{200d}\u{1f469}b", 4, true),
            "a\u{2026}"
        );
        assert_eq!(
            bounded_display_text(
                "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}x",
                4,
                true
            ),
            "\u{2026}"
        );
        // Middle elision: the head backs off a partial escape and
        // the tail never starts with an orphan combining mark or
        // the second half of a regional-indicator pair (either
        // would render on the ellipsis / as a boxed letter).
        let line = bounded_display_line(&"\u{202e}".repeat(1000), KeepJoining);
        assert_eq!(
            line,
            format!(
                "{}\u{2026}{}",
                "\\u{202e}".repeat(31),
                "\\u{202e}".repeat(16)
            )
        );
        let orphan_mark = format!("{}e\u{301}{}", "x".repeat(300), "y".repeat(127));
        assert_eq!(
            bounded_display_line(&orphan_mark, KeepJoining),
            format!("{}\u{2026}{}", "x".repeat(255), "y".repeat(127))
        );
        let orphan_indicator = format!("{}\u{1f1fb}\u{1f1f3}{}", "x".repeat(300), "y".repeat(127));
        assert_eq!(
            bounded_display_line(&orphan_indicator, KeepJoining),
            format!("{}\u{2026}{}", "x".repeat(255), "y".repeat(127))
        );
        // Title elision bounds the escaped form without splitting
        // an escape in the tail, and its tail likewise never
        // starts with an orphan combining mark.
        assert_eq!(
            bounded_title_line(&"\u{200b}".repeat(96), 96, 64),
            format!("{}\u{2026}{}", "\\u{200b}".repeat(8), "\\u{200b}".repeat(3))
        );
        let title = format!("{}e\u{301}{}", "a".repeat(100), "b".repeat(30));
        assert_eq!(
            bounded_title_line(&title, 96, 64),
            format!("{}\u{2026}{}", "a".repeat(64), "b".repeat(30))
        );
    }

    #[test]
    fn verbatim_elision_never_splits_grapheme_cluster() {
        // Verbatim (non-escape) clusters at a prefix cut drop
        // whole: a combining sequence, a variation-selector
        // sequence and an emoji-modifier sequence never leave
        // their base before the ellipsis (the regional-indicator
        // pair, emoji ZWJ sequence and flag tag sequence are
        // pinned by the escape/cluster test above).
        for cluster in ["e\u{301}", "\u{2764}\u{fe0f}", "\u{1f44b}\u{1f3fd}"] {
            assert_eq!(
                bounded_display_text(&format!("ab{cluster}cd"), 4, true),
                "ab\u{2026}",
                "{cluster:?}"
            );
            assert_eq!(
                bounded_rendered_prefix(&format!("ab{cluster}cd"), 4),
                "ab\u{2026}",
                "{cluster:?}"
            );
        }
        // A non-emoji ZWJ/ZWNJ cluster ends right after the
        // joiner, so a head budget landing there must drop the
        // cluster whole instead of stripping only the joiner and
        // leaving its base as half a cluster before the ellipsis.
        assert_eq!(
            bounded_display_text("xa\u{200d}bcdef", 4, true),
            "x\u{2026}"
        );
        assert_eq!(
            bounded_display_text("x\u{6cc}\u{200c}\u{62e}yzw", 4, true),
            "x\u{2026}"
        );
        // Middle elision, head side: the same joiner cluster
        // straddling the title/line head budget drops whole,
        // and a two-char verbatim cluster straddling it does
        // too; the result stays within the cap.
        let title = format!("{}a\u{200d}b{}", "x".repeat(62), "y".repeat(50));
        assert_eq!(
            bounded_title_line(&title, 96, 64),
            format!("{}\u{2026}{}", "x".repeat(62), "y".repeat(31))
        );
        let line = format!("{}a\u{200d}b{}", "x".repeat(253), "y".repeat(200));
        assert_eq!(
            bounded_display_line(&line, KeepJoining),
            format!("{}\u{2026}{}", "x".repeat(253), "y".repeat(128))
        );
        for cluster in [
            "e\u{301}",
            "\u{2764}\u{fe0f}",
            "\u{1f44b}\u{1f3fd}",
            "\u{1f1fb}\u{1f1f3}",
        ] {
            let title = format!("{}{cluster}{}", "x".repeat(63), "y".repeat(50));
            assert_eq!(
                bounded_title_line(&title, 96, 64),
                format!("{}\u{2026}{}", "x".repeat(63), "y".repeat(31)),
                "{cluster:?}"
            );
        }
        // Middle elision, tail side: a tail budget landing
        // inside a verbatim cluster starts after it, so the
        // tail never opens with an orphan combining mark,
        // variation selector, emoji modifier, the second half
        // of a regional-indicator pair, or the remainder of an
        // emoji ZWJ sequence.
        for (cluster, tail_len) in [
            ("e\u{301}", 30),
            ("\u{2764}\u{fe0f}", 30),
            ("\u{1f44b}\u{1f3fd}", 30),
            ("\u{1f1fb}\u{1f1f3}", 30),
            ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 28),
        ] {
            let title = format!("{}{cluster}{}", "a".repeat(100), "b".repeat(tail_len));
            assert_eq!(
                bounded_title_line(&title, 96, 64),
                format!("{}\u{2026}{}", "a".repeat(64), "b".repeat(tail_len)),
                "{cluster:?}"
            );
            let line = format!("{}{cluster}{}", "a".repeat(300), "b".repeat(127));
            let shown = bounded_display_line(&line, KeepJoining);
            assert!(
                shown.chars().count() <= MAX_DISPLAY_LINE_CHARS
                    && shown.ends_with(&"b".repeat(127))
                    && !shown.contains(cluster),
                "{cluster:?}: {shown:?}"
            );
        }
        // A cluster far longer than the cut slack (a ZWJ chain,
        // a combining run) at the tail cut drops whole instead
        // of leaving its remainder against the ellipsis.
        let zwj_chain = format!("\u{1f468}{}", "\u{200d}\u{1f469}".repeat(100));
        let title = format!("{}{zwj_chain}{}", "a".repeat(100), "b".repeat(20));
        assert_eq!(
            bounded_title_line(&title, 96, 64),
            format!("{}\u{2026}{}", "a".repeat(64), "b".repeat(20))
        );
        let combining_run = format!("e{}", "\u{301}".repeat(200));
        let line = format!("{}{combining_run}{}", "a".repeat(300), "b".repeat(100));
        let shown = bounded_display_line(&line, KeepJoining);
        assert!(
            shown.chars().count() <= MAX_DISPLAY_LINE_CHARS
                && shown.ends_with(&"b".repeat(100))
                && !shown.contains('\u{301}'),
            "{shown:?}"
        );
    }

    #[test]
    fn bounded_title_escapes_invisible_and_elides() {
        // Controls flatten to spaces; the shared invisible set
        // escapes, so a caption differing from a plain one only
        // by an isolated zero-width char (or a BOM/soft hyphen)
        // stays visibly distinct in the title bar instead of
        // impersonating it; script-context spelling and a
        // joining joiner stay as written.
        assert_eq!(bounded_title_line("a\nb\tc", 96, 64), "a b c");
        assert_eq!(
            bounded_title_line(
                "Safe\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}txt \u{200d} x",
                96,
                64
            ),
            "Safe\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{ad}txt \\u{200d} x"
        );
        assert_eq!(
            bounded_title_line("safe\u{200b}\u{2060}\u{feff}", 96, 64),
            "safe\\u{200b}\\u{2060}\\u{feff}"
        );
        assert_ne!(
            bounded_title_line("safe\u{200b}", 96, 64),
            bounded_title_line("safe", 96, 64)
        );
        // The cap bounds the escaped form: a caption of nothing
        // but invisible chars elides to the cap instead of
        // expanding past it, and stays visibly non-empty.
        let shown = bounded_title_line(&"\u{200b}".repeat(96), 96, 64);
        assert!(shown.chars().count() <= 96, "{shown:?}");
        assert!(shown.contains('\\'), "{shown:?}");
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        let context = format!("{england} \u{2801}\u{2800}\u{2803} \u{2764}\u{fe0f}");
        assert_eq!(bounded_title_line(&context, 96, 64), context);
        let long = format!("HEAD{}TAIL", "t".repeat(500));
        let shown = bounded_title_line(&long, 96, 64);
        assert_eq!(shown.chars().count(), 96);
        assert!(
            shown.starts_with("HEAD") && shown.ends_with("TAIL"),
            "{shown}"
        );
        assert!(shown.contains('\u{2026}'));
    }
}
