//! The one window-title length bound every backend applies.
//!
//! Window titles feed the same matching commands on every
//! platform (exists / in-focus checks, close / switch / move by
//! title, the title picker), so the title a backend hands to the
//! matcher must not depend on which OS produced it. Backends used
//! to disagree: some cut titles at a few hundred characters,
//! another kept roughly a kilobyte and dropped longer titles
//! entirely, so a long title could match on one platform and
//! silently never match on another.
//!
//! The shared rule: keep at most [`MAX_WINDOW_TITLE_CHARS`]
//! Unicode scalar values, cut on a character boundary. The bound
//! is generous enough that real titles survive whole, and finite
//! so a pathological title cannot hand the matchers (which poll
//! in wait loops) an unbounded string.

/// Most characters of a window title any backend reports.
pub(crate) const MAX_WINDOW_TITLE_CHARS: usize = 4096;

/// UTF-16 units a backend must be able to read to guarantee the
/// first [`MAX_WINDOW_TITLE_CHARS`] characters are present: a
/// character outside the BMP takes two units, so twice the
/// character bound always covers it.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const MAX_WINDOW_TITLE_UTF16_UNITS: usize = MAX_WINDOW_TITLE_CHARS * 2;

/// Truncate `title` to [`MAX_WINDOW_TITLE_CHARS`] characters on a
/// character boundary; shorter titles pass through unchanged.
pub(crate) fn bound_window_title(mut title: String) -> String {
    if let Some((byte_idx, _)) = title.char_indices().nth(MAX_WINDOW_TITLE_CHARS) {
        title.truncate(byte_idx);
    }
    title
}

/// Decode UTF-16 title units (lossily, so a lone surrogate
/// becomes U+FFFD instead of dropping the title) and apply the
/// shared bound. Callers size their read buffer to
/// [`MAX_WINDOW_TITLE_UTF16_UNITS`] so the bound, not the buffer,
/// decides where a long title ends — a surrogate pair is never
/// split by the cut.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn window_title_from_utf16(units: &[u16]) -> String {
    bound_window_title(String::from_utf16_lossy(units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_titles_pass_through_unchanged() {
        assert_eq!(bound_window_title(String::new()), "");
        assert_eq!(bound_window_title("Notes".into()), "Notes");
        let exact = "a".repeat(MAX_WINDOW_TITLE_CHARS);
        assert_eq!(bound_window_title(exact.clone()), exact);
    }

    #[test]
    fn long_titles_truncate_to_the_shared_bound() {
        // Well past every backend's old per-OS limit (a few
        // hundred chars, or ~1 KiB of UTF-8 before the title was
        // dropped outright): the title survives, cut once at the
        // shared bound instead of vanishing or ending early.
        let title = "a".repeat(MAX_WINDOW_TITLE_CHARS + 500);
        let bounded = bound_window_title(title);
        assert_eq!(bounded.chars().count(), MAX_WINDOW_TITLE_CHARS);
        assert!(bounded.bytes().all(|b| b == b'a'));
    }

    #[test]
    fn bound_counts_characters_not_bytes() {
        // 400 CJK chars are 1200 UTF-8 bytes: a byte budget would
        // drop or cut this title, the character bound keeps it.
        let cjk = "\u{6f22}".repeat(400);
        assert_eq!(bound_window_title(cjk.clone()), cjk);
        // Astral characters count once, not per UTF-8 byte or
        // UTF-16 unit.
        let emoji = "\u{1f600}".repeat(MAX_WINDOW_TITLE_CHARS + 1);
        let bounded = bound_window_title(emoji);
        assert_eq!(bounded.chars().count(), MAX_WINDOW_TITLE_CHARS);
        assert!(bounded.chars().all(|c| c == '\u{1f600}'));
    }

    #[test]
    fn utf16_titles_bound_without_splitting_surrogate_pairs() {
        // A buffer of MAX_WINDOW_TITLE_UTF16_UNITS units holds
        // exactly MAX_WINDOW_TITLE_CHARS astral characters.
        let units: Vec<u16> = "\u{1f600}"
            .repeat(MAX_WINDOW_TITLE_CHARS + 10)
            .encode_utf16()
            .take(MAX_WINDOW_TITLE_UTF16_UNITS)
            .collect();
        let title = window_title_from_utf16(&units);
        assert_eq!(title.chars().count(), MAX_WINDOW_TITLE_CHARS);
        assert!(title.chars().all(|c| c == '\u{1f600}'));
        // A lone surrogate in the source degrades to U+FFFD; the
        // rest of the title still matches.
        assert_eq!(
            window_title_from_utf16(&[b'a' as u16, 0xd800, b'b' as u16]),
            "a\u{fffd}b"
        );
    }
}
