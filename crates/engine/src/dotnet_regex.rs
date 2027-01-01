//! .NET regex syntax vs the `regex` crate (internal notes AC20 / DOC-4).
//!
//! The specified behaviour evaluates user patterns with .NET `Regex`, whose syntax is
//! a superset of the Rust `regex` crate's: lookahead/lookbehind
//! (`(?=…)`, `(?!…)`, `(?<=…)`, `(?<!…)`), backreferences (`\1`, `\k<name>`),
//! conditionals (`(?(…)…|…)`), balancing groups (`(?<a-b>…)`), atomic groups
//! (`(?>…)`), the contiguous-match anchor (`\G`, translated to `\A` —
//! exact here because every caller does a single-shot `is_match` from
//! position 0, and .NET satisfies `\G` only at `startat` on the first
//! match attempt), .NET named-group spellings
//! (`(?'name'…)` / `(?<name>…)`) and .NET Unicode block names
//! (`\p{IsGreekandCoptic}`).
//!
//! Before this module the three IF commands disagreed on a pattern the
//! `regex` crate rejects: IF WINDOW EXISTS returned silent `false`, while
//! IF WINDOW IN FOCUS and IF PROCESS EXISTS panicked into the playback
//! engine's `catch_unwind`, which shows "Error executing command" and
//! continues at the NEXT command — i.e. inside the IF body, the TRUE branch
//! — for a pattern that is perfectly valid .NET. A condition that cannot be
//! evaluated must never execute its gated body.
//!
//! The fix has three layers:
//! 1. **Translate** the .NET spellings with exact Rust equivalents:
//!    `(?'name'…)` / `(?<name>…)` → `(?P<name>…)`, `(?#…)` comments are
//!    stripped (they carry no semantics), and `\p{Is…}` / `\P{Is…}`
//!    Unicode block names expand to the block's code-point ranges
//!    ([`unicode_blocks`], Unicode 15.1.0) — inside a character class the
//!    ranges splice in directly, outside it they become a class of their
//!    own. Translated patterns compile and match exactly as .NET would
//!    (modulo the surrogate cut-out: see `unicode_blocks`). The same
//!    layer rewrites three spellings both engines read differently
//!    from .NET: a non-multiline `$` becomes `(?:\n?\z)` (.NET `$`
//!    also matches before a single final newline; both engines'
//!    `$` is end-of-haystack only — the translation consumes that
//!    newline, so `foo$\n` remains a bounded residual, and a
//!    pattern enabling Multiline anywhere routes to layer 3
//!    instead, where both `$` meanings are exact), `[\b]` becomes
//!    `[\u{8}]` (backspace inside a class in .NET; the `regex`
//!    crate rejects the spelling), and a literal `{,m}` brace
//!    sequence is escaped to `\{,m}` (not a quantifier in .NET;
//!    the `regex` crate rejects it). `[^]` needs no translation:
//!    .NET has no empty class, a `]` right after `[` / `[^` is a
//!    literal member in all three engines, so `[^]` alone is
//!    unterminated everywhere.
//! 2. **Evaluate** lookahead/lookbehind, backreferences (`\1`, `\k<name>`),
//!    atomic groups and conditionals for real with the `fancy-regex`
//!    backtracking engine (DOC-4, 2026-12-11): those are valid .NET and now
//!    match instead of taking the false branch. A `fancy-regex` match error
//!    (the engine's 1,000,000-step backtrack limit — .NET has none) logs
//!    and reports no-match rather than hanging or panicking. Group-number
//!    and group-name conditionals (`(?(1)…|…)`, `(?(<name>)…|…)`,
//!    `(?(name)…|…)` — the bare-name spelling is rewritten to the angle
//!    form) are `fancy-regex`-native. Lookaround conditions
//!    (`(?(?=…)…|…)`, `(?(?<=…)…|…)`, and their negated forms) are
//!    rewritten as `(?:P(?:yes)|N(?:no))` where `P` is the lookaround as
//!    written and `N` its negation, so the else branch is only reached
//!    when the assertion is false and a failing yes-branch never falls
//!    through to the no-branch — exactly .NET's conditional semantics.
//!    The rewrite is only applied when the condition's assertion holds no
//!    capturing group or backreference (duplicating it would renumber
//!    groups); anything else stays unsupported.
//! 3. **Evaluate balancing groups** (`(?<a-b>…)`, `(?<-a>…)`, quote
//!    spellings too) with the dedicated backtracking evaluator in
//!    [`crate::balancing_regex`] (DOC-4, 2026-12-11): they are stack
//!    manipulation over capture groups, which neither engine can
//!    express, so a pattern containing one routes there whole. A
//!    lookaround condition whose assertion captures or backreferences
//!    (`(?(?=(a))…|…)`) routes there whole too: the layer-2 rewrite
//!    would duplicate the assertion and renumber its captures, while
//!    the evaluator runs the assertion once and lets its captures
//!    persist into the yes-branch, as .NET does. Character-class
//!    subtraction (`[a-z-[b]]`, nested included) and explicitly
//!    numbered group definitions (`(?<2>…)`) route there whole too:
//!    neither regex engine evaluates them, and the evaluator does.
//!    Multi-digit digit escapes (`\16`, `\80`, `\040`) route there
//!    whole too: `fancy-regex` reads every digit as a backreference
//!    number, while .NET reads `\10` and greater as a backreference
//!    only when that group is defined, otherwise as an octal
//!    character escape (up to three octal digits), and a multi-digit
//!    escape starting with `8`/`9` that names no group as a literal
//!    digit — exactly what the evaluator implements. Inside a
//!    character class a digit escape is never a backreference in
//!    .NET: `\0`–`\7` start an octal character escape of up to
//!    three octal digits (`[\16]` is U+000E, `[\1]` is U+0001) and
//!    `\8` / `\9` are the literal digits (Microsoft Learn,
//!    "Character Escapes": `\nnn` is octal, and an unrecognized
//!    escape matches the character itself). Neither engine accepts
//!    those spellings in a class (both report a backreference
//!    error), so the translator rewrites them to `\u{…}` / the
//!    literal digit in place, keeping the pattern's existing
//!    `regex` / `fancy-regex` routing; patterns routed to the
//!    evaluator for another construct get the same semantics from
//!    its class parser. The same routing covers the remaining
//!    valid .NET constructs neither engine evaluates faithfully:
//!    the explicit-capture option (`(?n)`, `(?flags-n:…)` — both
//!    engines reject the `n` flag), the end anchor `\Z` (rejected
//!    by `regex`, and `fancy-regex`'s `\n*$` lookahead also matches
//!    before two trailing newlines, where .NET allows only one
//!    final `\n`), the character escapes `\e`, `\cX` and a bare
//!    `\0` (rejected by `regex`; `fancy-regex` reads `\0` as a
//!    backreference to group 0), `\e` / `\cX` inside a character
//!    class, a capture name defined more than once
//!    (`(?<w>a)|(?<w>b)` — .NET gives both definitions one group
//!    number and a capture stack, both engines reject the
//!    duplicate name), and a named group combined with a numbered
//!    reference (`(?<a>x)(y)\1`, `(?(1)…|…)` — .NET numbers
//!    unnamed groups before named ones, `fancy-regex` numbers by
//!    opening paren and rejects the numbered backreference
//!    outright). The evaluator implements all of these, so
//!    such patterns route there whole instead of taking the
//!    invalid-pattern path. The same routing covers the inverse
//!    mismatch — text both engines evaluate with a DIFFERENT
//!    meaning than .NET: an unescaped `[` or `&&` inside a
//!    character class is a literal member in .NET (no nested-class
//!    union, POSIX classes or intersection), but set operations
//!    in both engines (`[a&&b]` is the empty intersection there),
//!    so those patterns route to the evaluator's .NET class
//!    parser instead of silently matching a different language.
//! 4. **Detect** the constructs no engine here can evaluate —
//!    unparseable conditional forms and the evaluator's own bounded
//!    subset limits — and report them as
//!    [`UserRegex::UnsupportedDotNet`] instead of letting them reach
//!    `Regex::new`. Callers treat that as condition-false (jump to
//!    ELSE/ENDIF) and log the reason — deterministic and safe, never the
//!    TRUE branch. Patterns invalid in .NET too still fail compilation and
//!    keep the established panic path (C# throws `ArgumentException`; see
//!    ENG-9), so the two cases stay distinguishable.
//!
//! Still open: the layer-4 constructs above. `\G` is NOT in
//! that list anymore: it translates to `\A` (see [`translate_dotnet_pattern`]).
//! That translation is exact only because every call site in this
//! codebase is a single-shot `is_match` from position 0 (IF WINDOW IN
//! FOCUS / IF PROCESS EXISTS / IF WINDOW EXISTS / `TitleMatcher` / the
//! macOS title matcher) — .NET satisfies `\G` only at `startat` (0 here)
//! on the first match attempt, so it behaves exactly like `\A` there
//! (Microsoft Learn, `Regex.Match`: "The `\G` anchor is satisfied at
//! `startat`"; regular-expressions.info: "During the first match attempt,
//! `\G` matches at the start of the string in the way `\A` does"). A
//! future call site doing iterative matching (`Matches` / `NextMatch`)
//! must NOT reuse this translation: there `\G` means "where the previous
//! match ended", which `\A` cannot express.

use crate::unicode_blocks::{block_ranges, normalise_block_name};
use regex::{Regex, RegexBuilder};

/// Result of translating a user-supplied .NET regex pattern for the `regex`
/// crate (or `fancy-regex`, for the backtracking constructs).
pub enum TranslatedPattern {
    /// The pattern, translated where needed, ready for `Regex::new` /
    /// `RegexBuilder`. Unchanged when no .NET-only spelling was present.
    Ready(String),
    /// The pattern, translated where needed, ready for
    /// `fancy_regex::RegexBuilder` — it uses lookahead/lookbehind,
    /// backreferences, atomic groups and/or conditionals, which only the
    /// backtracking engine evaluates.
    Fancy(String),
    /// The specified behaviour pattern, untranslated: it contains a balancing
    /// group, a lookaround condition whose assertion captures,
    /// character-class subtraction, an explicitly numbered group
    /// definition, a multi-digit digit escape, or another construct
    /// only the evaluator implements (`(?n)`, `\Z`, `\e`, `\cX`,
    /// bare `\0`, a duplicated capture name, a named group with a
    /// numbered reference), so the whole
    /// pattern is evaluated by
    /// [`crate::balancing_regex`] instead of either regex engine.
    Balancing(String),
    /// The pattern uses .NET-only syntax neither engine can evaluate.
    /// The `&'static str` names the construct for the log line.
    UnsupportedDotNet(&'static str),
    /// Invalid in .NET too, in a way the translator can tell apart
    /// but `fancy-regex` would silently evaluate (a conditional with
    /// a second top-level `|`, a relative group condition). The
    /// `&'static str` names the construct for the panic message.
    Invalid(&'static str),
}

/// Result of compiling a user-supplied .NET regex pattern.
pub enum UserRegex {
    /// Compiled and ready to match.
    Ready(Regex),
    /// Compiled with the `fancy-regex` backtracking engine and ready to
    /// match (lookaround / backreferences / atomic groups).
    Fancy(fancy_regex::Regex),
    /// Compiled by the balancing-group evaluator
    /// ([`crate::balancing_regex`]) and ready to match.
    Balancing(crate::balancing_regex::BalancingRegex),
    /// Valid .NET syntax neither engine can evaluate (see
    /// [`TranslatedPattern::UnsupportedDotNet`]). Treat the condition as
    /// no-match; do not panic.
    UnsupportedDotNet(&'static str),
    /// Invalid in .NET too — compilation failed on the translated pattern.
    /// The specified behaviour error message is kept for the panic message.
    Invalid(String),
}

/// Translate a user-supplied .NET pattern for the `regex` crate (or
/// `fancy-regex`, when the pattern needs a backtracking engine).
///
/// * `(?'name'…)` and `(?<name>…)` (valid .NET group names: ASCII letter or
///   `_` first, then ASCII letters/digits/`_`) become `(?P<name>…)`.
/// * `(?#…)` comments are stripped (they end at the first `)`).
/// * `\p{Is…}` / `\P{Is…}` Unicode block names expand to the block's
///   ranges (see [`translate_unicode_block`]); an unknown block name is
///   left untouched so compilation fails, exactly as .NET throws for it.
/// * Lookahead/lookbehind, backreferences (`\1`, `\k<name>`, `\k'name'`)
///   and atomic groups route to [`TranslatedPattern::Fancy`] — the
///   `fancy-regex` engine evaluates them for real (verified against its
///   0.16 sources + a probe binary).
/// * Conditionals route to [`TranslatedPattern::Fancy`] too, translated
///   where `fancy-regex` needs a different spelling: group-number and
///   group-name conditions are native to it (a bare `(?(name)…)` is
///   rewritten to `(?(<name>)…)`), and lookaround conditions are
///   rewritten as `(?:P(?:yes)|N(?:no))` (see [`translate_conditional`]).
///   A conditional whose lookaround condition captures routes the
///   whole pattern to the balancing evaluator instead (below); a
///   conditional whose form neither engine parses returns
///   [`TranslatedPattern::UnsupportedDotNet`].
/// * Balancing groups (either spelling), lookaround conditions
///   whose assertion captures or backreferences, character-class
///   subtraction (`[a-z-[b]]`), explicitly numbered group
///   definitions (`(?<2>…)`, `(?'2'…)`), multi-digit digit
///   escapes (`\16`, `\80`, `\040` — .NET's octal-ambiguity rules,
///   which `fancy-regex` does not implement), and the other
///   evaluator-only constructs (`(?n)` explicit capture, `\Z`,
///   `\e`, `\cX`, bare `\0`, `\e`/`\cX` in a class, a capture
///   name defined twice, a named group with a numbered
///   backreference or numeric conditional — see
///   [`contains_evaluator_only_construct`]), and a class containing
///   an unescaped `[` or `&&` (literal members in .NET, set
///   operations in both engines — see
///   [`contains_nested_class_or_intersection`]) route the whole pattern,
///   untranslated, to [`TranslatedPattern::Balancing`] — the
///   caller must not compile it with either regex engine. `\G` translates to
///   `\A`: exact for every call site here (all single-shot `is_match`
///   from position 0 — see the module docs); inside a character class
///   `\G` is passed through unchanged, as before.
/// * A non-multiline `$` outside a class is rewritten to
///   `(?:\n?\z)`, `[\b]` to `[\u{8}]`, and a literal `{,m}` /
///   `{,}` brace sequence is escaped (see the module docs). A
///   pattern enabling Multiline anywhere and containing a `$`
///   routes to the balancing evaluator instead (see
///   [`contains_multiline_flag_and_dollar`]).
/// * Digit escapes inside a character class are rewritten: `\0`–`\7`
///   plus up to two more octal digits become `\u{…}` (`[\16]` →
///   `[\u{E}]`, `[\0-\7]` → `[\u{0}-\u{7}]`) and `\8` / `\9`
///   become the literal digit — .NET never reads a class digit
///   escape as a backreference, but both engines reject the
///   spelling as one.
/// * Everything else is passed through unchanged, including `(?P<name>…)`,
///   inline flags and character classes. Escaped parentheses and anything
///   inside `[...]` is never mistaken for group syntax.
///
/// A numeric group name (`(?<1>…)`) is an explicitly numbered group
/// definition: it routes the pattern to the balancing evaluator and
/// evaluates there at any magnitude .NET allows (`(?<10001>…)`
/// included; `(?<0>…)` is invalid, as in .NET). Character-class
/// subtraction routes the
/// same way. Patterns with none of the routed constructs keep their
/// existing `regex` / `fancy-regex` routing (the `$` / `[\b]` /
/// `{,m}` rewrites above stay on that route).
pub fn translate_dotnet_pattern(pattern: &str) -> TranslatedPattern {
    translate_dotnet_pattern_depth(pattern, 0)
}

/// [`translate_dotnet_pattern`] with the lookaround-conditional
/// nesting depth, so a pattern nesting conditionals tens of
/// thousands deep reports unsupported instead of overflowing the
/// stack in the recursive fragment translation.
fn translate_dotnet_pattern_depth(pattern: &str, depth: usize) -> TranslatedPattern {
    if contains_balancing_group(pattern)
        || contains_capturing_lookaround_conditional(pattern)
        || contains_class_subtraction_or_numbered_group(pattern)
        || contains_multi_digit_digit_escape(pattern)
        || contains_evaluator_only_construct(pattern)
        || contains_nested_class_or_intersection(pattern)
        || contains_multiline_flag_and_dollar(pattern)
    {
        return TranslatedPattern::Balancing(pattern.to_string());
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0;
    let mut in_class = false;
    // `]` right after `[` or `[^` is a literal, not the class close.
    let mut class_first = false;
    // Set when the pattern needs the backtracking engine (lookaround,
    // backrefs, atomic groups); the translated text is then compiled with
    // `fancy-regex` instead of the `regex` crate.
    let mut needs_fancy = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            // An escape is a class element, so a `]` after it closes
            // the class (`[\d](?=x)` — without this the class never
            // closed in the scan and the lookahead was missed).
            if in_class {
                class_first = false;
            }
            // .NET Unicode block names: `\p{Is…}` / `\P{Is…}`. Expanded
            // here (both inside and outside character classes); an
            // unknown block name is left untouched so compilation fails,
            // exactly as .NET throws `ArgumentException` for it.
            if (n == 'p' || n == 'P') && i + 2 < chars.len() && chars[i + 2] == '{' {
                if let Some((expansion, end)) =
                    translate_unicode_block(&chars, i, in_class, n == 'P')
                {
                    out.push_str(&expansion);
                    i = end;
                    continue;
                }
            }
            if in_class && n == 'b' {
                // Inside a character class `\b` is the backspace
                // character U+0008 in .NET (Microsoft Learn,
                // "Character Classes"), not a word boundary. The
                // `regex` crate rejects the spelling in a class,
                // so rewrite it in place, like the class digit
                // escapes below; a range endpoint keeps working
                // (`[\b-\t]`).
                out.push_str("\\u{8}");
                i += 2;
                continue;
            }
            if in_class && n.is_ascii_digit() {
                // .NET class digit escapes are never backreferences:
                // `\0`-`\7` start an octal character escape of up
                // to three octal digits, `\8` / `\9` are the
                // literal digits. Both engines reject the spelling
                // as a backreference, so rewrite it in place; the
                // digits the escape does not consume stay literal
                // class members (`[\1011]` is `A` and `1`,
                // `[\18]` is U+0001 and `8`).
                if n == '8' || n == '9' {
                    out.push(n);
                    i += 2;
                    continue;
                }
                let mut value = n as u32 - '0' as u32;
                let mut consumed = 1usize;
                while consumed < 3
                    && i + 1 + consumed < chars.len()
                    && ('0'..='7').contains(&chars[i + 1 + consumed])
                {
                    value = value * 8 + (chars[i + 1 + consumed] as u32 - '0' as u32);
                    consumed += 1;
                }
                out.push_str(&format!("\\u{{{value:X}}}"));
                i += 1 + consumed;
                continue;
            }
            if !in_class {
                match n {
                    // Numbered / named backreferences: `fancy-regex`
                    // evaluates them (both `\k<name>` and `\k'name'`).
                    '1'..='9' => needs_fancy = true,
                    'G' => {
                        // `\G` is exactly `\A` for a single-shot
                        // `is_match` from position 0 (see the module
                        // docs): .NET satisfies `\G` only at `startat`
                        // on the first match attempt, and every caller
                        // here searches from 0 with no previous match.
                        // Both engines support `\A`, so the pattern
                        // stays `Ready` — no `fancy-regex` needed.
                        out.push_str("\\A");
                        i += 2;
                        continue;
                    }
                    'k' if i + 2 < chars.len() && (chars[i + 2] == '<' || chars[i + 2] == '\'') => {
                        needs_fancy = true;
                    }
                    _ => {}
                }
            }
            out.push(c);
            out.push(n);
            i += 2;
            continue;
        }
        if in_class {
            if c == ']' && !class_first {
                in_class = false;
            }
            if c != '^' || !class_first {
                class_first = false;
            }
            out.push(c);
            i += 1;
            continue;
        }
        match c {
            '$' => {
                // Without Multiline, .NET `$` matches at the end
                // of the string or before a single final `\n`
                // (Microsoft Learn, "Anchors"); both engines'
                // `$` is end-of-haystack only, so a title ending
                // in a newline silently missed. Translate to
                // `(?:\n?\z)`, which keeps the pattern on its
                // existing Ready/Fancy route (routing every `$`
                // pattern to a backtracking engine would give
                // the common `^title$` shape a step limit it
                // never had). The translation consumes the final
                // newline where .NET's anchor is zero-width, so
                // a following token that must match that same
                // newline (`foo$\n`) still diverges — a bounded
                // residual, like `\G`'s call-site restriction.
                // Patterns that enable Multiline anywhere route
                // to the evaluator instead (see
                // `contains_multiline_flag_and_dollar`), where
                // `$` before any `\n` is exact.
                out.push_str("(?:\\n?\\z)");
                i += 1;
            }
            '{' if is_open_minimum_brace(&chars, i) => {
                // `{,m}` / `{,}` is not a quantifier in .NET
                // (Microsoft Learn, "Quantifiers": only `{n}`,
                // `{n,}` and `{n,m}` are), so the braces are
                // literal text. The `regex` crate rejects the
                // spelling outright, sending a valid .NET
                // pattern down the invalid-pattern path; escape
                // the brace and let the rest copy through as
                // literals (a following `?` then quantifies the
                // literal `}`, as in .NET).
                out.push_str("\\{");
                i += 1;
            }
            '[' => {
                in_class = true;
                class_first = true;
                out.push(c);
                i += 1;
            }
            '(' => {
                if i + 1 < chars.len() && chars[i + 1] == '?' {
                    if i + 2 >= chars.len() {
                        out.push(c);
                        i += 1;
                        continue;
                    }
                    match chars[i + 2] {
                        '=' | '!' => {
                            // Lookahead: `fancy-regex` evaluates it.
                            needs_fancy = true;
                            out.push('(');
                            out.push('?');
                            out.push(chars[i + 2]);
                            i += 3;
                        }
                        '<' => {
                            if i + 3 < chars.len() {
                                match chars[i + 3] {
                                    '=' | '!' => {
                                        // Lookbehind: `fancy-regex`
                                        // evaluates it.
                                        needs_fancy = true;
                                        out.push('(');
                                        out.push('?');
                                        out.push('<');
                                        out.push(chars[i + 3]);
                                        i += 4;
                                    }
                                    _ => {
                                        // `(?<name>…)` or `(?<a-b>…)` balancing.
                                        match translate_angle_group(&chars, i) {
                                            AngleGroup::Translated { replacement, end } => {
                                                out.push_str(&replacement);
                                                i = end;
                                            }
                                            AngleGroup::Unsupported(what) => {
                                                return TranslatedPattern::UnsupportedDotNet(what);
                                            }
                                            AngleGroup::LeaveAsIs => {
                                                out.push(c);
                                                i += 1;
                                            }
                                        }
                                    }
                                }
                            } else {
                                out.push(c);
                                i += 1;
                            }
                        }
                        '(' => {
                            // Conditional — see `translate_conditional`.
                            match translate_conditional(&chars, i, depth) {
                                Conditional::Translated { replacement, end } => {
                                    needs_fancy = true;
                                    out.push_str(&replacement);
                                    i = end;
                                }
                                Conditional::PassThrough { end } => {
                                    needs_fancy = true;
                                    out.push('(');
                                    out.push('?');
                                    out.push('(');
                                    i = end;
                                }
                                Conditional::Unsupported(what) => {
                                    return TranslatedPattern::UnsupportedDotNet(what);
                                }
                                Conditional::Invalid(what) => {
                                    return TranslatedPattern::Invalid(what);
                                }
                            }
                        }
                        '>' => {
                            // Atomic group: `fancy-regex` evaluates it.
                            needs_fancy = true;
                            out.push('(');
                            out.push('?');
                            out.push('>');
                            i += 3;
                        }
                        '#' => {
                            // `(?#comment)` — ends at the first `)`.
                            match chars[i + 3..].iter().position(|&c| c == ')') {
                                Some(rel) => {
                                    i += 3 + rel + 1;
                                }
                                None => {
                                    out.push(c);
                                    i += 1;
                                }
                            }
                        }
                        '\'' => {
                            // `(?'name'…)` — .NET's other named-group
                            // spelling (`(?` + `'name'`).
                            match translate_quote_group(&chars, i) {
                                QuoteGroup::Translated { replacement, end } => {
                                    out.push_str(&replacement);
                                    i = end;
                                }
                                QuoteGroup::LeaveAsIs => {
                                    out.push(c);
                                    i += 1;
                                }
                            }
                        }
                        _ => {
                            out.push(c);
                            i += 1;
                        }
                    }
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    if needs_fancy {
        TranslatedPattern::Fancy(out)
    } else {
        TranslatedPattern::Ready(out)
    }
}

enum AngleGroup {
    Translated { replacement: String, end: usize },
    Unsupported(&'static str),
    LeaveAsIs,
}

/// Translate `(?<name>…)` starting at `chars[start] == '('`.
/// `end` is the index just past the closing `>`.
fn translate_angle_group(chars: &[char], start: usize) -> AngleGroup {
    // chars[start..] == "(?<" + name + ">" + ...
    let mut j = start + 3;
    let mut name = String::new();
    while j < chars.len() && chars[j] != '>' {
        name.push(chars[j]);
        j += 1;
    }
    if j >= chars.len() {
        return AngleGroup::LeaveAsIs;
    }
    if name.contains('-') {
        return AngleGroup::Unsupported("balancing group");
    }
    if valid_group_name(&name) {
        AngleGroup::Translated {
            replacement: format!("(?P<{name}>"),
            end: j + 1,
        }
    } else {
        AngleGroup::LeaveAsIs
    }
}

enum QuoteGroup {
    Translated { replacement: String, end: usize },
    LeaveAsIs,
}

/// Translate `(?'name'…)` starting at `chars[start] == '('`.
/// `end` is the index just past the closing `'`.
fn translate_quote_group(chars: &[char], start: usize) -> QuoteGroup {
    // chars[start..] == "(?'" + name + "'" + ...
    let mut j = start + 3;
    let mut name = String::new();
    while j < chars.len() && chars[j] != '\'' {
        name.push(chars[j]);
        j += 1;
    }
    if j >= chars.len() {
        return QuoteGroup::LeaveAsIs;
    }
    if valid_group_name(&name) {
        QuoteGroup::Translated {
            replacement: format!("(?P<{name}>"),
            end: j + 1,
        }
    } else {
        QuoteGroup::LeaveAsIs
    }
}

/// .NET group names translated here: ASCII letter or `_` first, then ASCII
/// letters, digits or `_`. Anything else is left for `Regex::new` to reject
/// (numeric names, empty names, names with other characters).
fn valid_group_name(name: &str) -> bool {
    let mut it = name.chars();
    match it.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    it.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Render ranges as regex character-class items: `\u{370}-\u{3FF}\u{1F00}`.
fn format_ranges(ranges: &[(u32, u32)]) -> String {
    let mut out = String::new();
    for &(lo, hi) in ranges {
        if lo == hi {
            out.push_str(&format!("\\u{{{lo:X}}}"));
        } else {
            out.push_str(&format!("\\u{{{lo:X}}}-\\u{{{hi:X}}}"));
        }
    }
    out
}

/// Complement of `ranges` over the scalar-value domain
/// `U+0000..=U+D7FF` plus `U+E000..=U+10FFFF` (surrogates excluded — a
/// Rust `&str` can never hold one, and the `regex` crate rejects them in
/// classes). `ranges` must be sorted and non-overlapping (true for the
/// block table in [`crate::unicode_blocks`]).
fn complement_ranges(ranges: &[(u32, u32)]) -> Vec<(u32, u32)> {
    const SEGMENTS: [(u32, u32); 2] = [(0, 0xD7FF), (0xE000, 0x10FFFF)];
    let mut out = Vec::new();
    for (seg_lo, seg_hi) in SEGMENTS {
        let mut next = seg_lo;
        for &(lo, hi) in ranges {
            if hi < seg_lo || lo > seg_hi {
                continue;
            }
            let lo = lo.max(seg_lo);
            let hi = hi.min(seg_hi);
            if lo > next {
                out.push((next, lo - 1));
            }
            next = next.max(hi + 1);
        }
        if next <= seg_hi {
            out.push((next, seg_hi));
        }
    }
    out
}

/// Expand `\p{Is…}` / `\P{Is…}` starting at `chars[start] == '\\'`.
/// Returns the replacement text and the index just past the closing `}`,
/// or `None` when the escape is not a known block name (the caller then
/// leaves it untouched, so compilation fails exactly as .NET throws
/// `ArgumentException` for an unknown block name).
///
/// Outside a character class the expansion is a class of its own
/// (`[…]` / `[^…]`); inside one the ranges splice in directly, and a
/// negated block splices its complement over the scalar-value domain.
/// A block with no matchable code points (the surrogate-only blocks)
/// expands to a never-matching class (nested, inside a class).
fn translate_unicode_block(
    chars: &[char],
    start: usize,
    in_class: bool,
    negated: bool,
) -> Option<(String, usize)> {
    let mut j = start + 3;
    while j < chars.len() && chars[j] != '}' {
        j += 1;
    }
    if j >= chars.len() {
        return None;
    }
    let name: String = chars[start + 3..j].iter().collect();
    let prefix = name.get(..2)?;
    if !prefix.eq_ignore_ascii_case("is") {
        return None;
    }
    let block = name.get(2..)?;
    let ranges = block_ranges(&normalise_block_name(block))?;
    let ranges_text = format_ranges(ranges);
    // The full scalar-value domain (surrogates excluded — the `regex`
    // crate rejects ranges spanning them), used for empty / negated
    // expansions.
    let all_scalars = format_ranges(&complement_ranges(&[]));
    let expansion = if in_class {
        if negated {
            format_ranges(&complement_ranges(ranges))
        } else if ranges.is_empty() {
            // Never-matching nested class: splicing nothing would leave
            // a class made only of empty expansions as the invalid `[]`.
            format!("[^{all_scalars}]")
        } else {
            ranges_text
        }
    } else if negated {
        if ranges.is_empty() {
            format!("[{all_scalars}]")
        } else {
            format!("[^{ranges_text}]")
        }
    } else if ranges.is_empty() {
        // A block with no matchable code points (surrogate-only blocks):
        // a class matching nothing.
        format!("[^{all_scalars}]")
    } else {
        format!("[{ranges_text}]")
    };
    Some((expansion, j + 1))
}

/// Index just past the end of the character class starting at `open`
/// (`chars[open] == '['`), or `chars.len()` when it never closes.
/// Handles the `]`-right-after-`[` / `[^` literal rule and escapes
/// inside the class.
fn skip_class(chars: &[char], open: usize) -> usize {
    let mut i = open + 1;
    if i < chars.len() && chars[i] == '^' {
        i += 1;
    }
    // A `]` in first position is a literal.
    if i < chars.len() && chars[i] == ']' {
        i += 1;
    }
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            ']' => return i + 1,
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index just past the `)` matching the `(` at `open`, or `None` when the
/// group never closes. Escapes, character classes and `(?#…)` comments
/// are skipped so a `)` inside one of them never counts.
fn find_group_end(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '[' {
            i = skip_class(chars, i);
            continue;
        }
        if c == '(' && i + 2 < chars.len() && chars[i + 1] == '?' && chars[i + 2] == '#' {
            match chars[i + 3..].iter().position(|&x| x == ')') {
                Some(rel) => {
                    i += 3 + rel + 1;
                    continue;
                }
                None => return None,
            }
        }
        if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

/// Offset of the first `|` at depth 0 within `chars[from..to]`, or `None`.
/// Escapes, character classes and `(?#…)` comments are skipped.
fn find_top_level_pipe(chars: &[char], from: usize, to: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = from;
    while i < to {
        let c = chars[i];
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '[' {
            i = skip_class(chars, i).min(to);
            continue;
        }
        if c == '(' && i + 2 < chars.len() && chars[i + 1] == '?' && chars[i + 2] == '#' {
            match chars[i + 3..].iter().position(|&x| x == ')') {
                Some(rel) => {
                    i += 3 + rel + 1;
                    continue;
                }
                None => return None,
            }
        }
        if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth = depth.saturating_sub(1);
        } else if c == '|' && depth == 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// True when the inside of a lookaround condition (the chars between the
/// lookaround opener and its closing paren) holds a capturing group
/// (`(…)`, `(?<name>…)`, `(?'name'…)`, `(?P<name>…)`), a backreference,
/// or a nested conditional. Those must stay unsupported: the conditional
/// rewrite duplicates the assertion, which would renumber the captures.
fn lookaround_condition_has_captures(inner: &[char]) -> bool {
    let mut i = 0;
    while i < inner.len() {
        let c = inner[i];
        if c == '\\' {
            if i + 1 < inner.len() {
                let n = inner[i + 1];
                if ('1'..='9').contains(&n) {
                    return true;
                }
                if n == 'k' && i + 2 < inner.len() && (inner[i + 2] == '<' || inner[i + 2] == '\'')
                {
                    return true;
                }
            }
            i += 2;
            continue;
        }
        if c == '[' {
            i = skip_class(inner, i);
            continue;
        }
        if c == '(' {
            if i + 1 < inner.len() && inner[i + 1] == '?' {
                if i + 2 >= inner.len() {
                    i += 1;
                    continue;
                }
                match inner[i + 2] {
                    // Lookahead / lookbehind / atomic / non-capturing /
                    // flags: no capture.
                    '=' | '!' | '>' | ':' | 'i' | 'm' | 's' | 'x' | 'n' | '-' => {}
                    // `(?<name>…)` (capturing) or `(?<a-b>…)` (balancing);
                    // `(?<=` / `(?<!` are lookbehinds.
                    '<' => {
                        if i + 3 < inner.len() && (inner[i + 3] == '=' || inner[i + 3] == '!') {
                            // Lookbehind — no capture.
                        } else {
                            return true;
                        }
                    }
                    // `(?'name'…)` capturing; `(?(` nested conditional.
                    '\'' | '(' => return true,
                    // `(?P<name>…)` capturing; `(?P=name)` a backref.
                    'P' => return true,
                    _ => {}
                }
            } else {
                // Plain `(…)` capturing group.
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Translate a fragment (a conditional branch, or a lookaround
/// condition's inside) as a standalone pattern. `Ok` is the translated
/// text (plain or fancy — the caller is fancy either way); `Err` names
/// the unsupported construct, which poisons the whole conditional.
fn translate_fragment(text: &str, depth: usize) -> Result<String, &'static str> {
    match translate_dotnet_pattern_depth(text, depth) {
        TranslatedPattern::Ready(t) | TranslatedPattern::Fancy(t) => Ok(t),
        // Unreachable in practice: a balancing group, class
        // subtraction or numbered group anywhere routes the whole
        // pattern to the balancing evaluator before any conditional
        // translation happens.
        TranslatedPattern::Balancing(_) => Err("balancing group"),
        TranslatedPattern::UnsupportedDotNet(what) | TranslatedPattern::Invalid(what) => Err(what),
    }
}

enum Conditional {
    /// Emit `replacement` and resume the main scan at `end`.
    Translated { replacement: String, end: usize },
    /// Emit `(?(` verbatim, resume the main scan at `end`, and route
    /// the pattern to `fancy-regex` (group-number / group-name
    /// conditionals are native to it).
    PassThrough { end: usize },
    /// Valid .NET syntax neither engine can evaluate.
    Unsupported(&'static str),
    /// Invalid in .NET too (see [`TranslatedPattern::Invalid`]).
    Invalid(&'static str),
}

/// True when the group-reference conditional at `start` (condition
/// starting at `cond_start`) has a second top-level `|` in its body:
/// exactly one branch separator is valid in .NET, while
/// `fancy-regex` folds extra alternatives into the no-branch. An
/// unterminated conditional reports `false` and passes through so
/// the engine rejects it as invalid, like .NET throws.
fn conditional_has_extra_pipe(chars: &[char], start: usize, cond_start: usize) -> bool {
    let Some(cond_close) = chars[cond_start..].iter().position(|&c| c == ')') else {
        return false;
    };
    let body_start = cond_start + cond_close + 1;
    let Some(group_end) = find_group_end(chars, start) else {
        return false;
    };
    let body_end = group_end - 1;
    match find_top_level_pipe(chars, body_start, body_end) {
        Some(pipe) => find_top_level_pipe(chars, pipe + 1, body_end).is_some(),
        None => false,
    }
}

/// Translate a conditional starting at `chars[start] == '('`
/// (`chars[start..] == "(?(" …`).
///
/// * `(?(1)…|…)`, `(?(<name>)…|…)`, `(?('name')…|…)` pass through
///   verbatim: `fancy-regex` 0.16 parses group-reference conditions
///   natively. A bare `(?(name)…)` is rewritten to the angle form.
/// * Lookaround conditions `(?(?=X)Y|Z)` (and `(?!…)`, `(?<=…)`,
///   `(?<!…)`) are rewritten as `(?:P(?:Y)|N(?:Z))`, where `P` is the
///   lookaround as written and `N` its negation. `fancy-regex` 0.16
///   parses a conditional's condition greedily (`parse_re` swallows the
///   branches), so the .NET spelling is rejected there; the rewrite
///   keeps .NET's semantics exactly — the else branch is only reached
///   when the assertion is false, and a failing yes-branch never falls
///   through to the no-branch (the negated lookahead `N` fails when `P`
///   succeeded). The rewrite is only used when the assertion holds no
///   capturing group or backreference, because duplicating it would
///   renumber the captures; a capturing assertion routes the whole
///   pattern to the balancing evaluator before this scan runs (see
///   [`contains_capturing_lookaround_conditional`]).
/// * Anything else (a condition the parser cannot split, a
///   non-lookaround general expression) stays
///   [`Conditional::Unsupported`], except an unterminated conditional,
///   which passes through so the engine rejects it as invalid — .NET
///   throws for it too.
fn translate_conditional(chars: &[char], start: usize, depth: usize) -> Conditional {
    let k = start + 3;
    if k >= chars.len() {
        return Conditional::PassThrough { end: k };
    }
    match chars[k] {
        // Relative group condition (`(?(-1)…)`): `fancy-regex`
        // evaluates it, .NET has no such construct and throws.
        '+' | '-' => Conditional::Invalid("conditional"),
        // Group-number / named condition: native to fancy-regex,
        // except that a second top-level `|` is invalid in .NET
        // while `fancy-regex` folds the extra alternative into the
        // no-branch.
        '0'..='9' | '<' | '\'' => {
            if conditional_has_extra_pipe(chars, start, k) {
                Conditional::Invalid("conditional")
            } else {
                Conditional::PassThrough { end: k }
            }
        }
        '?' => {
            // Lookaround condition? The lookaround itself opens at
            // `k - 1` — that `(` is the third character of the `(?(`.
            let (negated, opener_len) =
                if k + 1 < chars.len() && (chars[k + 1] == '=' || chars[k + 1] == '!') {
                    (chars[k + 1] == '!', 3)
                } else if k + 2 < chars.len()
                    && chars[k + 1] == '<'
                    && (chars[k + 2] == '=' || chars[k + 2] == '!')
                {
                    (chars[k + 2] == '!', 4)
                } else {
                    // A `?` that starts no lookaround (e.g. the invalid
                    // `(?(?'name')…)` spelling, or a general-expression
                    // condition): .NET has no such construct, so there is
                    // nothing faithful to evaluate.
                    return Conditional::Unsupported("conditional");
                };
            if depth >= 250 {
                // Pathological nesting: the recursive fragment
                // translation would overflow the stack long before
                // either engine saw the pattern. Report unsupported
                // (logged false branch), never crash playback.
                return Conditional::Unsupported("conditional");
            }
            let Some(cond_end) = find_group_end(chars, k - 1) else {
                // Unterminated: pass through so the engine rejects it
                // as invalid, like .NET throws.
                return Conditional::PassThrough { end: k };
            };
            let inner = &chars[k - 1 + opener_len..cond_end - 1];
            if lookaround_condition_has_captures(inner) {
                // Unreachable via `translate_dotnet_pattern` (the whole
                // pattern routes to the balancing evaluator first);
                // kept as the safe fallback if the scanner and this
                // parser ever disagree.
                return Conditional::Unsupported("conditional with captures in lookaround");
            }
            let inner_text: String = inner.iter().collect();
            let Ok(inner_t) = translate_fragment(&inner_text, depth + 1) else {
                return Conditional::Unsupported("conditional");
            };
            let Some(cond_close) = find_group_end(chars, start) else {
                return Conditional::PassThrough { end: k };
            };
            let body_end = cond_close - 1;
            let (yes, no) = match find_top_level_pipe(chars, cond_end, body_end) {
                Some(pipe) => {
                    // A second top-level `|` is invalid in .NET, not
                    // a wider no-branch.
                    if find_top_level_pipe(chars, pipe + 1, body_end).is_some() {
                        return Conditional::Invalid("conditional");
                    }
                    (&chars[cond_end..pipe], &chars[pipe + 1..body_end])
                }
                None => (&chars[cond_end..body_end], &chars[0..0]),
            };
            let yes_text: String = yes.iter().collect();
            let no_text: String = no.iter().collect();
            let Ok(yes_t) = translate_fragment(&yes_text, depth + 1) else {
                return Conditional::Unsupported("conditional");
            };
            let Ok(no_t) = translate_fragment(&no_text, depth + 1) else {
                return Conditional::Unsupported("conditional");
            };
            let (positive, negative) = if opener_len == 3 {
                if negated {
                    ("(?!".to_string(), "(?=".to_string())
                } else {
                    ("(?=".to_string(), "(?!".to_string())
                }
            } else if negated {
                ("(?<!".to_string(), "(?<=".to_string())
            } else {
                ("(?<=".to_string(), "(?<!".to_string())
            };
            Conditional::Translated {
                replacement: format!(
                    "(?:{positive}{inner_t})(?:{yes_t})|{negative}{inner_t})(?:{no_t}))"
                ),
                end: cond_close,
            }
        }
        _ => {
            // Bare group name: `(?(name)…|…)` → `(?(<name>)…|…)`.
            let mut j = k;
            while j < chars.len() && chars[j] != ')' {
                j += 1;
            }
            if j >= chars.len() {
                return Conditional::PassThrough { end: k };
            }
            let name: String = chars[k..j].iter().collect();
            if !valid_group_name(&name) {
                Conditional::Unsupported("conditional")
            } else if conditional_has_extra_pipe(chars, start, k) {
                Conditional::Invalid("conditional")
            } else {
                Conditional::Translated {
                    replacement: format!("(?(<{name}>)"),
                    end: j + 1,
                }
            }
        }
    }
}

/// `Some(what)` when the pattern uses .NET-only syntax no engine here
/// can evaluate (unevaluatable conditionals, the balancing
/// evaluator's subset limits, …); `None` otherwise (the pattern may
/// still be invalid in both engines — that is [`UserRegex::Invalid`]'s
/// job, not this one's). Lookaround, backrefs, atomic groups,
/// evaluatable conditionals (capturing-lookaround ones included),
/// balancing groups, class subtraction and numbered groups are NOT
/// reported here: `fancy-regex` / the balancing evaluator evaluate
/// them.
pub fn unsupported_dotnet_syntax(pattern: &str) -> Option<&'static str> {
    match translate_dotnet_pattern(pattern) {
        TranslatedPattern::UnsupportedDotNet(what) => Some(what),
        TranslatedPattern::Balancing(original) => {
            match crate::balancing_regex::BalancingRegex::compile(&original, true) {
                Err(crate::balancing_regex::BalancingError::Unsupported(what)) => Some(what),
                _ => None,
            }
        }
        TranslatedPattern::Ready(_)
        | TranslatedPattern::Fancy(_)
        | TranslatedPattern::Invalid(_) => None,
    }
}

/// True when the pattern contains a balancing group (`(?<a-b>…)`,
/// `(?<-a>…)`, `(?'a-b'…)`), ignoring escapes, character classes and
/// `(?#…)` comments. A malformed hyphenated spec still counts: the
/// balancing evaluator then reports it invalid, as .NET does.
fn contains_balancing_group(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '[' => i = skip_class(&chars, i),
            '(' if i + 2 < chars.len() && chars[i + 1] == '?' => {
                match chars[i + 2] {
                    '#' => match chars[i + 3..].iter().position(|&c| c == ')') {
                        Some(rel) => i += 3 + rel + 1,
                        None => return false,
                    },
                    '<' | '\'' => {
                        let end = if chars[i + 2] == '<' { '>' } else { '\'' };
                        // Lookbehind `(?<=` / `(?<!` is not a group name.
                        if end == '>'
                            && i + 3 < chars.len()
                            && (chars[i + 3] == '=' || chars[i + 3] == '!')
                        {
                            i += 3;
                            continue;
                        }
                        let mut j = i + 3;
                        let mut hyphen = false;
                        while j < chars.len() && chars[j] != end {
                            if chars[j] == '-' {
                                hyphen = true;
                            }
                            j += 1;
                        }
                        if j < chars.len() && hyphen {
                            return true;
                        }
                        i += 3;
                    }
                    _ => i += 2,
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// True when the pattern contains a lookaround conditional whose
/// assertion holds a capturing group or a backreference
/// (`(?(?=(a))…|…)`, `(?(?<=…)…|…)`, negated forms too), ignoring
/// escapes, character classes and `(?#…)` comments. Those route the
/// whole pattern to the balancing evaluator: the `fancy-regex`
/// rewrite duplicates the assertion, which would renumber the
/// captures and break backreferences to them, while the evaluator
/// runs the assertion once and its captures persist into the
/// yes-branch, as in .NET. A non-capturing lookaround conditional
/// keeps the existing `fancy-regex` rewrite bit-for-bit.
fn contains_capturing_lookaround_conditional(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '[' => i = skip_class(&chars, i),
            '(' if i + 2 < chars.len() && chars[i + 1] == '?' => {
                match chars[i + 2] {
                    '#' => match chars[i + 3..].iter().position(|&c| c == ')') {
                        Some(rel) => i += 3 + rel + 1,
                        None => return false,
                    },
                    '(' => {
                        // Conditional. A lookaround condition opens
                        // at `i + 2`: `(?(` + `?=` / `?!` / `?<=` /
                        // `?<!`.
                        let opener_len = if i + 4 < chars.len()
                            && chars[i + 3] == '?'
                            && (chars[i + 4] == '=' || chars[i + 4] == '!')
                        {
                            Some(3)
                        } else if i + 5 < chars.len()
                            && chars[i + 3] == '?'
                            && chars[i + 4] == '<'
                            && (chars[i + 5] == '=' || chars[i + 5] == '!')
                        {
                            Some(4)
                        } else {
                            None
                        };
                        if let Some(opener_len) = opener_len {
                            if let Some(cond_end) = find_group_end(&chars, i + 2) {
                                let inner = &chars[i + 2 + opener_len..cond_end - 1];
                                if lookaround_condition_has_captures(inner) {
                                    return true;
                                }
                            }
                        }
                        i += 3;
                    }
                    _ => i += 2,
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// True when the pattern contains character-class subtraction
/// (`[a-z-[b]]`) or an explicitly numbered group definition
/// (`(?<2>…)`, `(?'2'…)`), ignoring escapes and `(?#…)` comments.
/// Neither the `regex` crate nor `fancy-regex` evaluates those, so
/// such patterns route whole to the balancing evaluator, which does
/// (DOC-4 final routing gap: previously they reached the `regex`
/// crate, rejected, and took the invalid-pattern path though valid
/// .NET). A numbered spec of any magnitude routes the same way and
/// evaluates there (sparse capture slots). Named groups, lookbehind
/// (`(?<=` / `(?<!`), conditional group references (`(?('2')…)`,
/// `(?(<2>)…)`, `(?(2)…)`) and backreferences (`\k<2>`) are not
/// definitions and do not route; subtraction-looking text inside a
/// class that is not subtraction (a literal `-`, `[a-]`, `[-a]`,
/// a class that already closed) does not route either — see
/// [`scan_class_for_subtraction`]. (`[a\-[]` is not subtraction,
/// but its unescaped inner `[` routes via
/// [`contains_nested_class_or_intersection`].)
fn contains_class_subtraction_or_numbered_group(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '[' => match scan_class_for_subtraction(&chars, i) {
                ClassScan::Subtraction => return true,
                ClassScan::End(end) => i = end,
            },
            '(' if i + 2 < chars.len() && chars[i + 1] == '?' => {
                match chars[i + 2] {
                    '#' => match chars[i + 3..].iter().position(|&c| c == ')') {
                        Some(rel) => i += 3 + rel + 1,
                        None => return false,
                    },
                    '<' | '\'' => {
                        let end = if chars[i + 2] == '<' { '>' } else { '\'' };
                        // Lookbehind `(?<=` / `(?<!` is not a group
                        // definition; keep scanning inside it, a
                        // numbered group may still hide there.
                        if end == '>'
                            && i + 3 < chars.len()
                            && (chars[i + 3] == '=' || chars[i + 3] == '!')
                        {
                            i += 3;
                            continue;
                        }
                        let mut j = i + 3;
                        while j < chars.len() && chars[j] != end {
                            j += 1;
                        }
                        // A spec that is all digits (and terminated)
                        // is an explicitly numbered definition. A
                        // hyphenated spec is a balancing group, which
                        // routes via `contains_balancing_group`.
                        if j < chars.len()
                            && j > i + 3
                            && chars[i + 3..j].iter().all(|c| c.is_ascii_digit())
                        {
                            return true;
                        }
                        i += 3;
                    }
                    _ => i += 2,
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// True when the pattern contains a multi-digit digit escape
/// (`\16`, `\80`, `\040`) outside a character class, ignoring
/// escapes and `(?#…)` comments. `fancy-regex` parses every digit
/// of such an escape as a backreference number, so `\16` with no
/// group 16 was an invalid-pattern error there; .NET instead reads
/// `\10` and greater as a backreference only when that group is
/// defined (unnamed groups first, then named — so a defined
/// multi-digit reference can also name a group `fancy-regex` numbers
/// differently), otherwise as an octal character escape of up to
/// three octal digits, and a multi-digit escape starting with
/// `8`/`9` that names no group as a literal digit (Microsoft Learn,
/// "Backreference Constructs"). The balancing evaluator implements
/// exactly that, so these patterns route there whole. Single-digit
/// escapes (`\1`–`\9`, always backreferences; `\0`, the null
/// character) keep their existing routing, as do `\k<16>` named
/// references and conditional group references (`(?(16)…)`),
/// neither of which is a digit escape. Digit escapes inside a
/// character class do not route either: they are never
/// backreferences in .NET, and the translator rewrites them to
/// `\u{…}` / the literal digit (see [`translate_dotnet_pattern`]).
fn contains_multi_digit_digit_escape(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if i + 2 < chars.len()
                    && chars[i + 1].is_ascii_digit()
                    && chars[i + 2].is_ascii_digit()
                {
                    return true;
                }
                i += 2;
            }
            '[' => i = skip_class(&chars, i),
            '(' if i + 3 < chars.len() && chars[i + 1] == '?' && chars[i + 2] == '#' => {
                match chars[i + 3..].iter().position(|&c| c == ')') {
                    Some(rel) => i += 3 + rel + 1,
                    None => return false,
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// True when a character class contains an unescaped `[` or `&&`,
/// ignoring escapes and `(?#…)` comments. .NET has no nested-class
/// union, POSIX classes or `&&` intersection: inside a class `[`
/// is a literal member (the subtraction spelling `-[` aside, which
/// already routes via
/// [`contains_class_subtraction_or_numbered_group`]) and `&` is a
/// literal too, so `[a&&b]` matches `a`, `&` or `b` and
/// `^[a[b]]$` / `^[[:alpha:]]$` match a class character plus the
/// trailing literal `]`. Both regex engines read the same text as
/// set operations instead — `[a&&b]` is the empty intersection
/// there, matching nothing at all — so such patterns route whole
/// to the balancing evaluator, whose class parser implements the
/// .NET reading. The scan is conservative: a `[` that is the
/// class's only member (`[[]`, where both readings agree) routes
/// too, rather than special-casing it.
fn contains_nested_class_or_intersection(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    let mut in_class = false;
    // `]` right after `[` or `[^` is a literal, not the class close.
    let mut class_first = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            if in_class {
                class_first = false;
            }
            i += 2;
            continue;
        }
        if in_class {
            if c == '[' || (c == '&' && chars.get(i + 1) == Some(&'&')) {
                return true;
            }
            if c == ']' && !class_first {
                in_class = false;
            }
            if c != '^' || !class_first {
                class_first = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                in_class = true;
                class_first = true;
                i += 1;
            }
            '(' if i + 3 < chars.len() && chars[i + 1] == '?' && chars[i + 2] == '#' => {
                match chars[i + 3..].iter().position(|&x| x == ')') {
                    Some(rel) => i += 3 + rel + 1,
                    None => return false,
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// True when the `{` at `chars[start]` opens a `{,m}` / `{,}`
/// literal brace sequence (see the translator's `{` arm): a comma
/// immediately after the brace, then only digits, then `}`.
fn is_open_minimum_brace(chars: &[char], start: usize) -> bool {
    if chars.get(start + 1) != Some(&',') {
        return false;
    }
    let mut j = start + 2;
    while j < chars.len() && chars[j].is_ascii_digit() {
        j += 1;
    }
    j < chars.len() && chars[j] == '}'
}

/// True when the pattern both enables the Multiline option
/// somewhere (`(?m)`, `(?im:…)`, `(?m-i)` — an `m` before any
/// `-` in a flag directive or scoped group) and contains an
/// unescaped `$` outside a character class, ignoring escapes,
/// classes and `(?#…)` comments. The translator rewrites a
/// non-multiline `$` to `(?:\n?\z)` (end of text, or one final
/// newline), which is wrong for a multiline `$` (before any
/// `\n`), and it does not track flag scope — so the combination
/// routes whole to the balancing evaluator, which implements
/// both anchor meanings exactly. Either half alone keeps its
/// existing routing: a multiline pattern with no `$` stays
/// Ready/Fancy, and a `$` with no multiline flag translates.
fn contains_multiline_flag_and_dollar(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    let mut in_class = false;
    // `]` right after `[` or `[^` is a literal, not the class close.
    let mut class_first = false;
    let mut multiline = false;
    let mut dollar = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            if in_class {
                class_first = false;
            }
            i += 2;
            continue;
        }
        if in_class {
            if c == ']' && !class_first {
                in_class = false;
            }
            if c != '^' || !class_first {
                class_first = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                in_class = true;
                class_first = true;
                i += 1;
            }
            '$' => {
                dollar = true;
                i += 1;
            }
            '(' if i + 2 < chars.len() && chars[i + 1] == '?' && chars[i + 2] == '#' => {
                match chars[i + 3..].iter().position(|&x| x == ')') {
                    Some(rel) => i += 3 + rel + 1,
                    None => return false,
                }
            }
            '(' if i + 1 < chars.len() && chars[i + 1] == '?' => {
                // Flag directive / scoped group: `(?[imnsx-]*[):]`
                // with an `m` among the flags before any `-`
                // enables Multiline. Anything else after `(?`
                // (a name, a conditional, an invalid flag letter)
                // is not this construct.
                let mut j = i + 2;
                while j < chars.len() && matches!(chars[j], 'i' | 'm' | 'n' | 's' | 'x' | '-') {
                    j += 1;
                }
                if j > i + 2 && j < chars.len() && (chars[j] == ')' || chars[j] == ':') {
                    let enabling = chars[i + 2..j]
                        .iter()
                        .take_while(|&&f| f != '-')
                        .any(|&f| f == 'm');
                    if enabling {
                        multiline = true;
                    }
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    multiline && dollar
}

/// True when the pattern contains a valid .NET construct only the
/// balancing evaluator implements, ignoring escapes, character
/// classes (except where noted) and `(?#…)` comments:
///
/// * the explicit-capture option `n` in a flag directive or scoped
///   group (`(?n)`, `(?-n)`, `(?in:…)`, `(?i-n:…)`) — neither
///   engine accepts the `n` flag, so such a pattern used to take
///   the invalid-pattern path (panic / TRUE branch in IF WINDOW IN
///   FOCUS, silent false in IF WINDOW EXISTS);
/// * `\Z` outside a class — `regex` rejects it, and the
///   `fancy-regex` spelling matches before any number of trailing
///   newlines where .NET allows at most one final `\n`;
/// * `\e`, `\cX` and a bare `\0` outside a class, and `\e` / `\cX`
///   inside one — `regex` rejects all of them and `fancy-regex`
///   reads `\0` as a backreference to group 0 (a multi-digit
///   `\0…` already routes via
///   [`contains_multi_digit_digit_escape`]; `[\0]` keeps the
///   translator's in-place rewrite);
/// * a capture name defined more than once (`(?<w>a)|(?<w>b)`,
///   either spelling, `(?P<w>…)` included for consistency with
///   the existing routing) — .NET assigns both definitions one
///   group number with a capture stack, both engines reject the
///   duplicate. A conditional reference (`(?(<w>)…)`) or a
///   backreference (`\k<w>`) is not a definition and does not
///   count;
/// * a named group definition together with a numbered reference
///   — a backreference (`\1`) or a numeric conditional
///   (`(?(1)…|…)`) outside a class. .NET numbers unnamed groups
///   first and named groups after them, wherever they open, so
///   in `(?<a>x)(y)\1` group 1 is `(y)`; `fancy-regex` numbers
///   by opening paren (testing the wrong group in a conditional)
///   and rejects a numbered backreference outright when any
///   named group is present, sending a valid .NET pattern down
///   the invalid-pattern path. The evaluator implements .NET
///   numbering, so the combination routes there whole. Either
///   half alone keeps its existing routing.
///
/// Lookalikes inside a class, after a backslash, or in a comment
/// do not route: `[(?n)]`, `\\Z` and `(?#\Z)` keep their existing
/// routing bit-for-bit.
fn contains_evaluator_only_construct(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    let mut in_class = false;
    // `]` right after `[` or `[^` is a literal, not the class close.
    let mut class_first = false;
    let mut defined_names: Vec<String> = Vec::new();
    // A numbered backreference / numeric conditional seen outside
    // a class; only routes when a named group is also defined
    // (see the doc comment), so it is judged at the end, once
    // definitions after the reference have been seen too.
    let mut numbered_reference = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            if i + 1 < chars.len() {
                let n = chars[i + 1];
                if in_class {
                    if n == 'e' || n == 'c' {
                        return true;
                    }
                    class_first = false;
                } else if matches!(n, 'Z' | 'e' | 'c' | '0') {
                    return true;
                } else if n.is_ascii_digit() {
                    // `\1`–`\9` (a multi-digit escape already
                    // routes via `contains_multi_digit_digit_escape`,
                    // but recording it here is harmless).
                    numbered_reference = true;
                }
            }
            i += 2;
            continue;
        }
        if in_class {
            if c == ']' && !class_first {
                in_class = false;
            }
            if c != '^' || !class_first {
                class_first = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                in_class = true;
                class_first = true;
                i += 1;
            }
            '(' if i + 1 < chars.len() && chars[i + 1] == '?' => {
                if i + 2 < chars.len() && chars[i + 2] == '#' {
                    match chars[i + 3..].iter().position(|&x| x == ')') {
                        Some(rel) => i += 3 + rel + 1,
                        None => return false,
                    }
                    continue;
                }
                // Flag directive / scoped group carrying `n`:
                // `(?[imnsx-]*[):]` with an `n` among the flags.
                // Anything else after `(?` (a name, a conditional,
                // an invalid flag letter) is not this construct.
                let mut j = i + 2;
                while j < chars.len() && matches!(chars[j], 'i' | 'm' | 'n' | 's' | 'x' | '-') {
                    j += 1;
                }
                if j > i + 2
                    && j < chars.len()
                    && (chars[j] == ')' || chars[j] == ':')
                    && chars[i + 2..j].contains(&'n')
                {
                    return true;
                }
                // Numeric conditional `(?(1)…|…)`: a numbered
                // reference, judged at the end like `\1`. A
                // lookaround condition (`(?((?=…)…|…)`) starts
                // with `(?`, not a digit, and does not count.
                if i + 3 < chars.len() && chars[i + 2] == '(' && chars[i + 3].is_ascii_digit() {
                    numbered_reference = true;
                }
                // Capture-name definition, for the duplicate check.
                // Lookbehind `(?<=` / `(?<!` is not a definition.
                let spec = if i + 2 < chars.len()
                    && chars[i + 2] == '<'
                    && !(i + 3 < chars.len() && (chars[i + 3] == '=' || chars[i + 3] == '!'))
                {
                    Some((i + 3, '>'))
                } else if i + 2 < chars.len() && chars[i + 2] == '\'' {
                    Some((i + 3, '\''))
                } else if i + 3 < chars.len() && chars[i + 2] == 'P' && chars[i + 3] == '<' {
                    Some((i + 4, '>'))
                } else {
                    None
                };
                if let Some((start, end_char)) = spec {
                    let mut j = start;
                    while j < chars.len() && chars[j] != end_char {
                        j += 1;
                    }
                    if j < chars.len() {
                        let name: String = chars[start..j].iter().collect();
                        // Numeric specs are explicitly numbered
                        // groups and hyphenated specs are balancing
                        // groups; both already route elsewhere.
                        if !name.is_empty()
                            && !name.contains('-')
                            && !name.chars().all(|c| c.is_ascii_digit())
                        {
                            if defined_names.contains(&name) {
                                return true;
                            }
                            defined_names.push(name);
                        }
                    }
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    numbered_reference && !defined_names.is_empty()
}

enum ClassScan {
    /// The class contains .NET subtraction (`-[` after a non-empty
    /// base group).
    Subtraction,
    /// No subtraction; index just past the class close (or
    /// `chars.len()` when it never closes).
    End(usize),
}

/// Scan the character class at `open` (`chars[open] == '['`) for
/// .NET class subtraction, mirroring the evaluator's
/// `parse_class_node`: `-[` is subtraction only after a non-empty
/// base group, a leading `-` is a literal, `-` before `]` is a
/// literal, ranges consume their `-`, escapes are single elements,
/// and a `]` right after `[` / `[^` is a literal. Anything the
/// evaluator would then reject (subtraction not the last element, a
/// missing outer close) still reports subtraction: routing it there
/// yields the same invalid-pattern outcome the `regex` crate's
/// rejection produced, never a guessed match.
fn scan_class_for_subtraction(chars: &[char], open: usize) -> ClassScan {
    let mut i = open + 1;
    if i < chars.len() && chars[i] == '^' {
        i += 1;
    }
    let mut items = false;
    let mut first = true;
    while i < chars.len() {
        let c = chars[i];
        if c == ']' && !first {
            return ClassScan::End(i + 1);
        }
        first = false;
        // `-[` after a non-empty base group is subtraction, not a
        // literal '-' and a nested class.
        if c == '-' && items && i + 1 < chars.len() && chars[i + 1] == '[' {
            return ClassScan::Subtraction;
        }
        // One class element: a predicate escape, or a single char
        // (escaped or not) that may start a range.
        if c == '\\' {
            if i + 1 >= chars.len() {
                return ClassScan::End(chars.len());
            }
            let e = chars[i + 1];
            if matches!(e, 'd' | 'D' | 'w' | 'W' | 's' | 'S') {
                items = true;
                i += 2;
                continue;
            }
            if e == 'p' || e == 'P' {
                // `\p{Name}` / `\pL` predicate: skip the whole
                // escape so a `-[` after it is seen as subtraction
                // (`[\w-[\d]]`, `[\p{Lu}-[A]]`).
                items = true;
                i += 2;
                if i < chars.len() && chars[i] == '{' {
                    while i < chars.len() && chars[i] != '}' {
                        i += 1;
                    }
                    i += 1; // past '}' (or past the end: loop exits)
                } else {
                    i += 1;
                }
                continue;
            }
            i += 2;
        } else {
            i += 1;
        }
        items = true;
        // Range? `-` followed by something other than the closing
        // `]`. `-[` here is subtraction (`[ab-[c]]`: the char just
        // read ends the base group).
        if i < chars.len() && chars[i] == '-' && i + 1 < chars.len() && chars[i + 1] != ']' {
            if chars[i + 1] == '[' {
                return ClassScan::Subtraction;
            }
            i += 1; // '-'
                    // The range's high end: one char, escaped or not.
            i += if i < chars.len() && chars[i] == '\\' {
                2
            } else {
                1
            };
        }
    }
    ClassScan::End(chars.len())
}

/// Where a regex-evaluation warning goes: a caller-supplied sink
/// that queues it for the GUI (playback — `queue_backend_warning`
/// on the host), receiving the dedup key and message. `None` keeps
/// the headless / edit-dialog-Test surface: one deduplicated
/// stderr line per pattern. The sink owns deduplication, like
/// `queue_backend_warning`.
pub type RegexWarningSink<'a> = Option<&'a dyn Fn(&str, String)>;

/// Warn that a pattern could not be evaluated within the match
/// step budget and was treated as no match. Both backtracking
/// engines (fancy-regex, the balancing evaluator) give up this
/// way on catastrophic patterns — .NET has no budget, so this is
/// a bounded divergence, but it must not be silent: the pattern
/// looks exactly like "window/process not there" forever, and
/// the old per-call stderr line repeated for every candidate
/// title/name and every WAIT poll while never reaching the GUI.
/// Key and message name the pattern only, never the command, so
/// the same pattern via IF/WAIT/CLOSE/SWITCH/MOVE WINDOW or
/// IF/WAIT FOR PROCESS warns once in total (the gate identity is
/// key + message; routing is per-pattern, so `detail` is stable
/// for a given pattern).
pub fn warn_regex_match_aborted(warn: RegexWarningSink<'_>, pattern: &str, detail: &str) {
    let key = format!("regex-match-aborted:{pattern}");
    let msg = format!(
        "Regex pattern {pattern:?} could not be evaluated within the match \
         step limit ({detail}); treating as no match (internal notes AC20)"
    );
    match warn {
        Some(sink) => sink(&key, msg),
        None => {
            // Headless / dialog-Test: stderr once per pattern,
            // capped like the other pattern logs so endless
            // distinct patterns cannot grow the set without bound
            // (past the cap, log every time as before).
            static LOGGED: std::sync::OnceLock<
                std::sync::Mutex<std::collections::HashSet<String>>,
            > = std::sync::OnceLock::new();
            let logged = LOGGED.get_or_init(|| std::sync::Mutex::new(Default::default()));
            let owed = {
                let mut logged = logged.lock().unwrap_or_else(|e| e.into_inner());
                if logged.contains(&key) {
                    false
                } else {
                    if logged.len() < 128 {
                        logged.insert(key);
                    }
                    true
                }
            };
            if owed {
                crate::err_line!("openrecorder: {msg}");
            }
        }
    }
}

/// Evaluate a `fancy-regex` pattern: `Ok` is the real .NET answer. `Err`
/// is the backtracking engine giving up (default 1,000,000-step limit —
/// .NET has none, so this is a bounded divergence): warn once per
/// pattern (GUI queue on playback, deduplicated stderr otherwise)
/// and report no-match rather than hang or panic. `pattern` is the
/// user's original spelling, for the warning.
pub fn fancy_is_match_warned(
    re: &fancy_regex::Regex,
    text: &str,
    pattern: &str,
    warn: RegexWarningSink<'_>,
) -> bool {
    match re.is_match(text) {
        Ok(matched) => matched,
        Err(_e) => {
            warn_regex_match_aborted(warn, pattern, "backtracking step limit");
            false
        }
    }
}

/// [`fancy_is_match_warned`] with the stderr-dedup surface; the
/// warning names the translated pattern the engine holds.
pub fn fancy_is_match(re: &fancy_regex::Regex, text: &str) -> bool {
    fancy_is_match_warned(re, text, re.as_str(), None)
}

/// Compile a user-supplied .NET pattern the way the IF commands do:
/// translate .NET-only spellings first, then build (case-insensitively when
/// asked, matching the specified `RegexOptions.IgnoreCase` call sites). Patterns
/// using lookaround/backrefs/atomic groups/conditionals are built with
/// `fancy-regex`.
pub fn compile_user_regex(pattern: &str, case_insensitive: bool) -> UserRegex {
    match translate_dotnet_pattern(pattern) {
        TranslatedPattern::UnsupportedDotNet(what) => UserRegex::UnsupportedDotNet(what),
        TranslatedPattern::Invalid(what) => UserRegex::Invalid(what.to_string()),
        TranslatedPattern::Ready(translated) => {
            match RegexBuilder::new(&translated)
                .case_insensitive(case_insensitive)
                .build()
            {
                Ok(re) => UserRegex::Ready(re),
                Err(e) => UserRegex::Invalid(e.to_string()),
            }
        }
        TranslatedPattern::Balancing(original) => {
            match crate::balancing_regex::BalancingRegex::compile(&original, case_insensitive) {
                Ok(re) => UserRegex::Balancing(re),
                Err(crate::balancing_regex::BalancingError::Unsupported(what)) => {
                    UserRegex::UnsupportedDotNet(what)
                }
                Err(crate::balancing_regex::BalancingError::Invalid(e)) => UserRegex::Invalid(e),
            }
        }
        TranslatedPattern::Fancy(translated) => {
            match fancy_regex::RegexBuilder::new(&translated)
                .case_insensitive(case_insensitive)
                .build()
            {
                Ok(re) => UserRegex::Fancy(re),
                Err(e) => UserRegex::Invalid(e.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(pattern: &str) -> String {
        match translate_dotnet_pattern(pattern) {
            TranslatedPattern::Ready(t) => t,
            TranslatedPattern::Fancy(t) => {
                panic!("{pattern:?} unexpectedly needs fancy-regex: {t:?}")
            }
            TranslatedPattern::UnsupportedDotNet(what) => {
                panic!("{pattern:?} unexpectedly unsupported: {what}")
            }
            TranslatedPattern::Balancing(_) => {
                panic!("{pattern:?} unexpectedly routes to the balancing evaluator")
            }
            TranslatedPattern::Invalid(what) => {
                panic!("{pattern:?} unexpectedly invalid: {what}")
            }
        }
    }

    fn unsupported(pattern: &str) -> &'static str {
        match translate_dotnet_pattern(pattern) {
            TranslatedPattern::UnsupportedDotNet(what) => what,
            TranslatedPattern::Ready(t) => panic!("{pattern:?} unexpectedly translated to {t:?}"),
            TranslatedPattern::Fancy(t) => {
                panic!("{pattern:?} unexpectedly needs fancy-regex: {t:?}")
            }
            TranslatedPattern::Balancing(_) => {
                panic!("{pattern:?} unexpectedly routes to the balancing evaluator")
            }
            TranslatedPattern::Invalid(what) => {
                panic!("{pattern:?} unexpectedly invalid: {what}")
            }
        }
    }

    #[test]
    fn translates_dotnet_named_groups() {
        assert_eq!(ready("(?'word'foo)"), "(?P<word>foo)");
        assert_eq!(ready("(?<word>foo)"), "(?P<word>foo)");
        assert_eq!(ready("(?i)(?<w>not)epad"), "(?i)(?P<w>not)epad");
        assert_eq!(ready("(?<a>x)(?<b>y)"), "(?P<a>x)(?P<b>y)");
        // Already-Rust spelling passes through unchanged.
        assert_eq!(ready("(?P<word>foo)"), "(?P<word>foo)");
        // Underscore/digit names are valid. A numeric-only spec is
        // an explicitly numbered group definition and routes to the
        // balancing evaluator (see
        // `subtraction_and_numbered_groups_route_to_the_balancing_evaluator`).
        assert_eq!(ready("(?<_w1>x)"), "(?P<_w1>x)");
        assert_eq!(ready("(?<>x)"), "(?<>x)");
    }

    fn fancy(pattern: &str) -> String {
        match translate_dotnet_pattern(pattern) {
            TranslatedPattern::Fancy(t) => t,
            TranslatedPattern::Ready(t) => panic!("{pattern:?} unexpectedly plain: {t:?}"),
            TranslatedPattern::UnsupportedDotNet(what) => {
                panic!("{pattern:?} unexpectedly unsupported: {what}")
            }
            TranslatedPattern::Balancing(_) => {
                panic!("{pattern:?} unexpectedly routes to the balancing evaluator")
            }
            TranslatedPattern::Invalid(what) => {
                panic!("{pattern:?} unexpectedly invalid: {what}")
            }
        }
    }

    #[test]
    fn lookaround_routes_to_fancy() {
        assert_eq!(fancy("a(?=b)"), "a(?=b)");
        assert_eq!(fancy("a(?!b)"), "a(?!b)");
        assert_eq!(fancy("a(?<=b)"), "a(?<=b)");
        assert_eq!(fancy("a(?<!b)"), "a(?<!b)");
        // A lookahead after an escaped backslash still counts.
        assert_eq!(fancy("a\\\\(?=b)"), "a\\\\(?=b)");
    }

    #[test]
    fn backrefs_and_atomic_groups_route_to_fancy() {
        assert_eq!(fancy("(\\w)\\1"), "(\\w)\\1");
        assert_eq!(fancy("(\\w)\\9"), "(\\w)\\9");
        assert_eq!(fancy("(?<w>a)\\k<w>"), "(?P<w>a)\\k<w>");
        assert_eq!(fancy("(?<w>a)\\k'w'"), "(?P<w>a)\\k'w'");
        assert_eq!(fancy("(?>a)"), "(?>a)");
        // Named groups still translate inside a fancy pattern.
        assert_eq!(fancy("(?<w>a)(?=b)"), "(?P<w>a)(?=b)");
    }

    #[test]
    fn balancing_groups_route_to_the_balancing_evaluator() {
        // Either spelling, anywhere in the pattern.
        for pat in [
            "(?<open>x)(?<close-open>y)",
            "(?'open'x)(?'-open'y)",
            "a(?<open>x)(?<-open>)b",
        ] {
            assert!(
                matches!(
                    translate_dotnet_pattern(pat),
                    TranslatedPattern::Balancing(_)
                ),
                "{pat:?} should route to the balancing evaluator"
            );
            assert_eq!(unsupported_dotnet_syntax(pat), None);
        }
        // Balancing-looking text in a class, escape or comment is not
        // a balancing group.
        assert_eq!(ready("[(?<a-b>x)]"), "[(?<a-b>x)]");
        assert_eq!(ready("\\(?<a-b>x)"), "\\(?<a-b>x)");
        assert_eq!(ready("(?#x(?<a-b>y)z"), "z");
        // Class subtraction and explicitly numbered groups inside an
        // evaluator-routed pattern evaluate now.
        assert_eq!(unsupported_dotnet_syntax("(?<d>x)(?<-d>)[a-z-[b]]"), None);
        assert_eq!(unsupported_dotnet_syntax("(?<d>x)(?<-d>)(?<2>y)"), None);
        // A huge explicit number evaluates too (sparse slots).
        assert_eq!(unsupported_dotnet_syntax("(?<d>x)(?<-d>)(?<10001>y)"), None);
        // A general-expression condition is not a .NET construct.
        assert_eq!(unsupported("(?(a|b)c|d)"), "conditional");
    }

    #[test]
    fn capturing_lookaround_conditionals_route_to_the_balancing_evaluator() {
        // Capturing / backreferencing assertions, all four lookaround
        // kinds, nested inside another conditional's branch.
        for pat in [
            "(?(?=(a))b|c)",
            "(?(?!(?<w>a))b|c)",
            "a(?(?<=(a))b|c)",
            "a(?(?<!(a))b|c)",
            r"(a)(?(?=\1)b|c)",
            "(?(?=x)(?(?=(a))b|c)|d)",
        ] {
            assert!(
                matches!(
                    translate_dotnet_pattern(pat),
                    TranslatedPattern::Balancing(_)
                ),
                "{pat:?} should route to the balancing evaluator"
            );
            assert_eq!(unsupported_dotnet_syntax(pat), None);
        }
        // Lookalikes in a class, escape or comment do not route.
        assert_eq!(ready("[(?(?=(a))b|c)]"), "[(?(?=(a))b|c)]");
        assert_eq!(
            ready("\\(\\?\\(\\?=\\(a\\)\\)b\\|c\\)"),
            "\\(\\?\\(\\?=\\(a\\)\\)b\\|c\\)"
        );
        // The comment ends at the first `)`, as in .NET.
        assert_eq!(ready("(?#x(?(?=(a))b|c))z"), ")b|c))z");
        // Ordinary patterns keep their existing routing bit-for-bit:
        // non-capturing lookaround conditionals still rewrite to
        // fancy-regex, plain lookaround/backrefs still fancy, plain
        // patterns still ready.
        assert_eq!(fancy("(?(?=x)a|b)"), "(?:(?=x)(?:a)|(?!x)(?:b))");
        assert_eq!(fancy("(a)?(?(1)b|c)"), "(a)?(?(1)b|c)");
        assert_eq!(fancy("a(?=b)"), "a(?=b)");
        assert_eq!(ready("notepad"), "notepad");
        assert_eq!(ready("(?<w>not)epad"), "(?P<w>not)epad");
    }

    #[test]
    fn compile_user_regex_capturing_lookaround_conditionals_match() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // The assertion's capture persists into the yes-branch; a
        // failing yes-branch never falls through to the no-branch.
        assert!(eval_matches(r"^(?(?=(?<w>a))a\k<w>|b)$", "aa"));
        assert!(eval_matches(r"^(?(?=(?<w>a))a\k<w>|b)$", "b"));
        assert!(!eval_matches(r"^(?(?=(?<w>a))a\k<w>|b)$", "ab"));
        // A backreference inside the assertion reads the earlier
        // capture.
        assert!(eval_matches(r"^(a)(?(?=\1)ab|c)$", "aab"));
        assert!(eval_matches(r"^(a)(?(?=\1)ab|c)$", "ac"));
        assert!(!eval_matches(r"^(a)(?(?=\1)ab|c)$", "aa"));
        // Capturing lookbehind condition.
        let pat = r"^(?:x|a)(?(?<=(?<w>a))b\k<w>|c)$";
        assert!(eval_matches(pat, "aba"));
        assert!(eval_matches(pat, "xc"));
        assert!(!eval_matches(pat, "xba"));
        assert!(!eval_matches(pat, "ac"));
        // Subtraction and numbered groups ride along in a pattern
        // routed only by its capturing conditional.
        assert!(eval_matches(
            r"^(?(?=(?<w>a))a[a-z-[b]]\k<w>|(?<2>c)\2)$",
            "aca"
        ));
        assert!(!eval_matches(
            r"^(?(?=(?<w>a))a[a-z-[b]]\k<w>|(?<2>c)\2)$",
            "aba"
        ));
        assert!(eval_matches(
            r"^(?(?=(?<w>a))a[a-z-[b]]\k<w>|(?<2>c)\2)$",
            "cc"
        ));
    }

    #[test]
    fn capturing_lookaround_conditional_backtracks_into_assertion() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // .NET lookaround is not atomic: when the yes-branch fails
        // with the assertion's first (greedy) capture, the engine
        // backtracks into the assertion for a shorter capture
        // instead of giving up — the same semantics the fancy-regex
        // rewrite gives non-capturing conditions. Here `w` must
        // shrink from "aaa" to "aa" for `a\k<w>` to fit "aaa".
        let pat = r"^(?(?=(?<w>a+))a\k<w>|b)$";
        assert!(eval_matches(pat, "aaa"));
        assert!(eval_matches(pat, "aaaa"));
        assert!(eval_matches(pat, "b"));
        assert!(!eval_matches(pat, "aab"));
        // Backtracking into the assertion never falls through to
        // the no-branch: the assertion can match, so only the
        // yes-branch is ever tried, even though "aaa" alone would
        // satisfy the no-branch.
        assert!(!eval_matches(r"^(?(?=(?<w>a+))a\k<w>b|aaa)$", "aaa"));
        // Capturing lookbehind condition: the assertion's capture
        // must shrink from "aaa" to "aa" for `b\k<w>` to fit. (The
        // no-branch needs the assertion to fail outright, hence
        // `a*` and a bare "c": after any `a` the lookbehind can
        // match, so only the yes-branch is ever tried.)
        let pat = r"^a*(?(?<=(?<w>a+))b\k<w>|c)$";
        assert!(eval_matches(pat, "aaabaa"));
        assert!(eval_matches(pat, "c"));
        assert!(!eval_matches(pat, "aaab"));
        assert!(!eval_matches(pat, "aac"));
        // A conditional has exactly one top-level `|` in .NET; a
        // second one is invalid there, not a wider no-branch.
        assert!(matches!(
            compile_user_regex(r"(?n)(a)?(?(1)b|c|d)", true),
            UserRegex::Invalid(_)
        ));
        assert!(matches!(
            compile_user_regex(r"(?(?=a)b|c|d)", true),
            UserRegex::Invalid(_)
        ));
        // Same for a group conditional on the fancy-regex path
        // (which would otherwise fold the extra alternative into
        // the no-branch), and for relative group conditions
        // (`(?(-1)…)`), which .NET does not have at all.
        assert!(matches!(
            compile_user_regex(r"(a)?(?(1)b|c|d)", true),
            UserRegex::Invalid(_)
        ));
        assert!(matches!(
            compile_user_regex(r"(a)?(?(-1)b|c)", true),
            UserRegex::Invalid(_)
        ));
        // A long literal sequence is not deep nesting: it must
        // match instead of tripping the evaluator's recursion-depth
        // bound (and must not grow the call stack per character).
        let long = format!("(?n)^{}$", "a".repeat(9_000));
        assert!(eval_matches(&long, &"a".repeat(9_000)));
        assert!(!eval_matches(&long, &"a".repeat(8_999)));
    }

    #[test]
    fn subtraction_and_numbered_groups_route_to_the_balancing_evaluator() {
        // Class subtraction in its forms, alone and mixed with
        // constructs that otherwise route elsewhere (lookahead,
        // a non-capturing lookaround conditional).
        for pat in [
            "[a-z-[b]]",
            "[^0-9-[a]]",
            "[a-z-[^b]]",
            "[a-z-[d-w-[m-o]]]",
            "[ab-[b]]",
            r"[\w-[\d]]",
            r"[\p{Lu}-[A]]",
            "[]-[a]]",
            "[a-[b]]x(?=y)",
            "(?(?=x)[a-[b]]|c)",
            // Explicitly numbered definitions, both spellings,
            // including inside a lookbehind.
            r"(?<2>a)\2",
            "(?'2'a)",
            r"(?<=(?<2>a))\2",
            "(?<10001>a)",
            "(?<0>a)",
        ] {
            assert!(
                matches!(
                    translate_dotnet_pattern(pat),
                    TranslatedPattern::Balancing(_)
                ),
                "{pat:?} should route to the balancing evaluator"
            );
        }
        assert_eq!(unsupported_dotnet_syntax("[a-z-[b]]"), None);
        assert_eq!(unsupported_dotnet_syntax(r"(?<2>a)\2"), None);
        // Past the old 10,000 sanity bound: routed and evaluated,
        // never unsupported and never a panic.
        assert_eq!(unsupported_dotnet_syntax("(?<10001>a)"), None);
        assert!(matches!(
            compile_user_regex(r"^(?<10001>a)\k<10001>$", true),
            UserRegex::Balancing(_)
        ));
        // Invalid in .NET too, so the invalid path is kept:
        // `(?<0>…)`, subtraction that is not the last class element,
        // and a missing outer class close.
        for pat in ["(?<0>a)", "[a-[b]c]", "[a-[b]"] {
            assert!(
                matches!(compile_user_regex(pat, true), UserRegex::Invalid(_)),
                "{pat:?} should stay invalid"
            );
        }
        // False positives must not route — existing routing is
        // bit-for-bit for patterns without the constructs: literal
        // `-` in a class, ranges, a class that already closed,
        // named groups, lookbehind, and subtraction/numbered
        // lookalikes in a class, escape or comment. (An escaped
        // `-` before `[` and a leading nested `[` are not
        // subtraction, but the unescaped `[` inside the class is
        // a literal member in .NET and a nested class in both
        // engines, so those two route to the evaluator — see
        // `compile_user_regex_class_brackets_and_ampersands_match_like_dotnet`.)
        assert_eq!(ready("[a-]"), "[a-]");
        assert_eq!(ready("[-a]"), "[-a]");
        assert_eq!(ready("[a-b-c]"), "[a-b-c]");
        assert_eq!(ready("[--0]"), "[--0]");
        for pat in [r"[a\-[]", "[[a]-[b]]"] {
            assert!(
                matches!(
                    translate_dotnet_pattern(pat),
                    TranslatedPattern::Balancing(_)
                ),
                "{pat:?} should route to the balancing evaluator"
            );
        }
        assert_eq!(ready("[(?<2>a)]"), "[(?<2>a)]");
        assert_eq!(ready(r"\(?<2>a)"), r"\(?<2>a)");
        assert_eq!(ready("(?#[a-[b]])z"), "z");
        assert_eq!(ready("(?<w2>a)"), "(?P<w2>a)");
        // Not a valid .NET group name (digit-led, not all digits):
        // left for the engine to reject, as before.
        assert_eq!(ready("(?<2w>a)"), "(?<2w>a)");
        assert_eq!(fancy("(?<=a)b"), "(?<=a)b");
        // Conditional group references and backreferences to a
        // numbered group are not definitions.
        assert_eq!(fancy("(a)?(?(<1>)b|c)"), "(a)?(?(<1>)b|c)");
        assert_eq!(fancy("(a)?(?('1')b|c)"), "(a)?(?('1')b|c)");
        assert_eq!(fancy(r"(a)\k<1>"), r"(a)\k<1>");
        // Ordinary patterns keep their existing routing.
        assert_eq!(ready("notepad"), "notepad");
        assert_eq!(fancy("a(?=b)"), "a(?=b)");
        assert_eq!(fancy("(?(?=x)a|b)"), "(?:(?=x)(?:a)|(?!x)(?:b))");
    }

    #[test]
    fn compile_user_regex_subtraction_and_numbered_groups_match() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // Subtraction alone (case-insensitivity reaches the
        // excluded set too).
        assert!(eval_matches("^[a-z-[b]]+$", "acd"));
        assert!(!eval_matches("^[a-z-[b]]+$", "abc"));
        assert!(!eval_matches("^[a-z-[b]]+$", "B"));
        // Numbered definition + backreference, sparse numbering.
        assert!(eval_matches(r"^(?<2>a)\2$", "aa"));
        assert!(!eval_matches(r"^(?<2>a)\2$", "ab"));
        assert!(eval_matches(r"^(a)(?<3>b)\3\1$", "abba"));
        assert!(!eval_matches(r"^(a)(?<3>b)\3\1$", "abab"));
        // Mixed with lookahead / a non-capturing conditional /
        // a conditional on the numbered group.
        assert!(eval_matches("^[a-z-[b]]+(?=c)", "ac"));
        assert!(!eval_matches("^[a-z-[b]]+(?=c)", "bc"));
        assert!(eval_matches("^(?(?=a)[a-[b]]|c)$", "a"));
        assert!(eval_matches("^(?(?=a)[a-[b]]|c)$", "c"));
        assert!(!eval_matches("^(?(?=a)[a-[b]]|c)$", "b"));
        assert!(eval_matches("^(?<2>a)?(?(2)b|c)$", "ab"));
        assert!(eval_matches("^(?<2>a)?(?(2)b|c)$", "c"));
        assert!(!eval_matches("^(?<2>a)?(?(2)b|c)$", "a"));
        assert!(!eval_matches("^(?<2>a)?(?(2)b|c)$", "b"));
    }

    #[test]
    fn multi_digit_digit_escapes_route_to_the_balancing_evaluator() {
        // .NET's octal-ambiguity rules (Microsoft Learn,
        // "Backreference Constructs") are not fancy-regex semantics:
        // it reads every digit as a backreference number, so these
        // route whole to the balancing evaluator, which implements
        // the .NET resolution.
        for pat in [r"^a\16$", r"^\80$", r"^\91$", r"^\040$", r"^(a)\10$"] {
            assert!(
                matches!(
                    translate_dotnet_pattern(pat),
                    TranslatedPattern::Balancing(_)
                ),
                "{pat:?} should route to the balancing evaluator"
            );
            assert_eq!(unsupported_dotnet_syntax(pat), None);
        }
        // Lookalikes keep their existing routing bit-for-bit: a
        // digit escape inside a class (rewritten to `\u{…}`, still
        // Ready — see `class_digit_escapes_translate_to_unicode`),
        // an escaped backslash before the digits, comment text,
        // single-digit backreferences, named references and
        // conditional group references.
        assert_eq!(ready(r"^[\16]$"), r"^[\u{E}](?:\n?\z)");
        assert_eq!(ready(r"^\\16$"), r"^\\16(?:\n?\z)");
        assert_eq!(ready(r"(?#\16)x"), "x");
        assert_eq!(fancy(r"^(\w)\1$"), r"^(\w)\1(?:\n?\z)");
        assert_eq!(fancy(r"^(?<w>a)\k<w>$"), r"^(?P<w>a)\k<w>(?:\n?\z)");
        assert_eq!(fancy("(a)?(?(1)b|c)"), "(a)?(?(1)b|c)");
    }

    #[test]
    fn compile_user_regex_multi_digit_digit_escapes_match_like_dotnet() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // No group 16: \16 is the octal character U+000E, not a
        // backreference and not \1 plus a literal 6.
        assert!(eval_matches(r"^a\16$", "a\u{e}"));
        assert!(!eval_matches(r"^a\16$", "a6"));
        // Only up to three octal digits are consumed; a following
        // digit is a literal.
        assert!(eval_matches(r"^\1011$", "A1"));
        assert!(eval_matches(r"^\169$", "\u{e}9"));
        // \040 is an octal space.
        assert!(eval_matches(r"^a\040b$", "a b"));
        // A multi-digit escape starting with 8/9 that names no
        // group is a literal digit; the rest are literals too.
        assert!(eval_matches(r"^\80$", "80"));
        assert!(eval_matches(r"^\91$", "91"));
        // A defined group 10 makes \10 a backreference.
        assert!(eval_matches(
            r"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\10$",
            "abcdefghijj"
        ));
        assert!(!eval_matches(
            r"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\10$",
            "abcdefghija"
        ));
        // .NET numbers unnamed groups first, then named ones: here
        // the named group is group 10 even though it opens first,
        // so \10 repeats "a", not the tenth group fancy-regex
        // would count.
        assert!(eval_matches(
            r"^(?<n>a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\10$",
            "abcdefghija"
        ));
        assert!(!eval_matches(
            r"^(?<n>a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\10$",
            "abcdefghijj"
        ));
        // Mixed with lookahead / a non-capturing conditional, the
        // rest of the pattern still evaluates.
        assert!(eval_matches(r"^\80(?=x)", "80x"));
        assert!(eval_matches(r"^(?(?=8)\80|9)$", "80"));
        assert!(eval_matches(r"^(?(?=8)\80|9)$", "9"));
    }

    #[test]
    fn class_digit_escapes_translate_to_unicode() {
        // Inside a class .NET never reads a digit escape as a
        // backreference (Microsoft Learn, "Character Escapes"):
        // `\0`-`\7` start an octal escape of up to three octal
        // digits, `\8` / `\9` are the literal digits. Both
        // engines reject the spelling as a backreference, so the
        // translator rewrites it and routing stays Ready/Fancy.
        assert_eq!(ready(r"^[\0]$"), r"^[\u{0}](?:\n?\z)");
        assert_eq!(ready(r"^[\1]$"), r"^[\u{1}](?:\n?\z)");
        assert_eq!(ready(r"^[\7]$"), r"^[\u{7}](?:\n?\z)");
        assert_eq!(ready(r"^[\16]$"), r"^[\u{E}](?:\n?\z)");
        assert_eq!(ready(r"^[\101]$"), r"^[\u{41}](?:\n?\z)");
        assert_eq!(ready(r"^[\040]$"), r"^[\u{20}](?:\n?\z)");
        assert_eq!(ready(r"^[\8]$"), r"^[8](?:\n?\z)");
        assert_eq!(ready(r"^[\9]$"), r"^[9](?:\n?\z)"); // Digits the escape does not consume stay literal members:
                                                        // only three octal digits, and `8`/`9` end an octal escape.
        assert_eq!(ready(r"^[\1011]$"), r"^[\u{41}1](?:\n?\z)");
        assert_eq!(ready(r"^[\18]$"), r"^[\u{1}8](?:\n?\z)");
        assert_eq!(ready(r"^[\80]$"), r"^[80](?:\n?\z)"); // Range endpoints rewrite the same way.
        assert_eq!(ready(r"^[\0-\7]$"), r"^[\u{0}-\u{7}](?:\n?\z)");
        assert_eq!(ready(r"^[\101-\132]$"), r"^[\u{41}-\u{5A}](?:\n?\z)");
        assert_eq!(ready(r"^[\8-\9]$"), r"^[8-9](?:\n?\z)"); // An escaped backslash before the digits is not an escape.
        assert_eq!(ready(r"^[\\16]$"), r"^[\\16](?:\n?\z)"); // A fancy-routed pattern rewrites in place too. (The class
                                                             // scan must close a class whose first element is an escape,
                                                             // or the lookahead after it is never seen.)
        assert_eq!(fancy(r"^[\d](?=x)"), r"^[\d](?=x)");
        assert_eq!(fancy(r"^[\16](?=x)"), r"^[\u{E}](?=x)");
        assert_eq!(fancy(r"^[\8](?=x)"), r"^[8](?=x)");
    }

    #[test]
    fn compile_user_regex_class_digit_escapes_match_like_dotnet() {
        fn matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Ready(re) => re.is_match(text),
                UserRegex::Fancy(re) => fancy_is_match(&re, text),
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // Octal character, not a backreference, not its digits.
        assert!(matches(r"^[\16]$", "\u{e}"));
        assert!(!matches(r"^[\16]$", "1"));
        assert!(!matches(r"^[\16]$", "6"));
        assert!(matches(r"^[\1]$", "\u{1}"));
        assert!(matches(r"^[\0]$", "\u{0}"));
        assert!(matches(r"^[\101]$", "A"));
        // Case-insensitivity reaches the rewritten character.
        assert!(matches(r"^[\101]$", "a"));
        // `\8` / `\9` are the literal digits.
        assert!(matches(r"^[\8]$", "8"));
        assert!(!matches(r"^[\8]$", "\u{8}"));
        assert!(matches(r"^[\9]$", "9"));
        // Leftover digits are separate class members.
        assert!(matches(r"^[\1011]$", "A"));
        assert!(matches(r"^[\1011]$", "1"));
        assert!(matches(r"^[\18]$", "\u{1}"));
        assert!(matches(r"^[\18]$", "8"));
        assert!(matches(r"^[\80]$", "8"));
        assert!(matches(r"^[\80]$", "0"));
        // Ranges over octal and literal-digit endpoints.
        assert!(matches(r"^[\0-\7]$", "\u{3}"));
        assert!(!matches(r"^[\0-\7]$", "a"));
        assert!(matches(r"^[\101-\132]$", "M"));
        assert!(matches(r"^[\8-\9]$", "9"));
        // Fancy-routed (lookahead) and evaluator-routed
        // (subtraction, incl. digit escapes in the excluded set)
        // patterns get the same class semantics.
        assert!(matches(r"^[\16](?=x)", "\u{e}x"));
        assert!(matches(r"^[\8](?=x)", "8x"));
        assert!(matches(r"^[\16-[a]]$", "\u{e}"));
        assert!(matches(r"^[\8-[a]]$", "8"));
        assert!(matches(r"^[\0-\7-[a]]$", "\u{3}"));
        assert!(matches(r"^[a-z-[\16]]$", "b"));
        assert!(!matches(r"^[a-z-[\16]]$", "\u{e}"));
        assert!(matches(r"^[a-z-[\8]]$", "b"));
        assert!(!matches(r"^[a-z-[\8]]$", "8"));
        // A reversed octal range is invalid, as in .NET.
        assert!(matches!(
            compile_user_regex(r"^[\20-\16]$", true),
            UserRegex::Invalid(_)
        ));
    }

    #[test]
    fn contiguous_anchor_translates_to_start_of_input() {
        // `\G` is `\A` for a single-shot `is_match` from position 0
        // (see the module docs) — and it stays a plain `Ready`
        // pattern, no `fancy-regex` needed.
        assert_eq!(ready("\\Gabc"), "\\Aabc");
        assert_eq!(ready("a\\Gb"), "a\\Ab");
        assert_eq!(ready("x|\\Gy"), "x|\\Ay");
        // Inside a character class `\G` is passed through unchanged,
        // as before (it is not an anchor there).
        assert_eq!(ready("[\\G]"), "[\\G]");
        // …and `unsupported_dotnet_syntax` no longer reports it.
        assert_eq!(unsupported_dotnet_syntax("\\Gabc"), None);
    }

    #[test]
    fn contiguous_anchor_matches_like_dotnet_is_match() {
        // .NET `Regex.IsMatch` satisfies `\G` only at `startat` (0):
        // `\Gabc` matches "abc" but not "xabc" — exactly `\Aabc`.
        let re = compile_user_regex("\\Gabc", true);
        assert!(matches!(re, UserRegex::Ready(_)));
        let UserRegex::Ready(re) = re else {
            unreachable!()
        };
        assert!(re.is_match("abc"));
        assert!(!re.is_match("xabc"));
        assert!(!re.is_match("ab"));
        // A bare `\G` matches at the start (including the empty
        // string, where position 0 is the only position).
        let UserRegex::Ready(bare) = compile_user_regex("\\G", true) else {
            panic!("bare \\G should compile")
        };
        assert!(bare.is_match(""));
        assert!(bare.is_match("abc"));
        // Mid-pattern `\G` can never be satisfied after consuming
        // input: `a\Gb` matches nothing, as in .NET's single `Match`.
        let UserRegex::Ready(mid) = compile_user_regex("a\\Gb", true) else {
            panic!("mid-pattern \\G should compile")
        };
        assert!(!mid.is_match("ab"));
        assert!(!mid.is_match("aab"));
    }

    #[test]
    fn conditionals_route_to_fancy() {
        // Group-number / group-name conditions are fancy-regex-native.
        assert_eq!(fancy("(?(1)a|b)"), "(?(1)a|b)");
        assert_eq!(fancy("(?(<w>)a|b)"), "(?(<w>)a|b)");
        assert_eq!(fancy("(?('w')a|b)"), "(?('w')a|b)");
        // A bare group name is rewritten to the angle form.
        assert_eq!(fancy("(?(w)a|b)"), "(?(<w>)a|b)");
        // Lookaround conditions become the double-lookahead rewrite:
        // the else branch is only reached when the assertion is false.
        assert_eq!(fancy("(?(?=x)a|b)"), "(?:(?=x)(?:a)|(?!x)(?:b))");
        assert_eq!(fancy("(?(?!x)a|b)"), "(?:(?!x)(?:a)|(?=x)(?:b))");
        assert_eq!(fancy("(?(?<=x)a|b)"), "(?:(?<=x)(?:a)|(?<!x)(?:b))");
        assert_eq!(fancy("(?(?<!x)a|b)"), "(?:(?<!x)(?:a)|(?<=x)(?:b))");
        // No else branch: the no-branch is an empty group.
        assert_eq!(fancy("(?(?=x)a)"), "(?:(?=x)(?:a)|(?!x)(?:))");
        // Named groups inside a branch still translate.
        assert_eq!(
            fancy("(?(?=x)(?<w>a)|b)"),
            "(?:(?=x)(?:(?P<w>a))|(?!x)(?:b))"
        );
    }

    #[test]
    fn unicode_block_names_expand_to_ranges() {
        assert_eq!(ready("\\p{IsBasicLatin}"), "[\\u{0}-\\u{7F}]");
        // "Greek and Coptic" is one block (U+0370–U+03FF); "Greek
        // Extended" (U+1F00–U+1FFF) is a separate block.
        assert_eq!(ready("\\p{IsGreekandCoptic}"), "[\\u{370}-\\u{3FF}]");
        assert_eq!(ready("\\p{IsGreekExtended}"), "[\\u{1F00}-\\u{1FFF}]");
        // Loose name matching: hyphens, case and underbars ignored.
        assert_eq!(ready("\\p{IsLatin-1Supplement}"), "[\\u{80}-\\u{FF}]");
        assert_eq!(ready("\\p{IsGREEK_AND_COPTIC}"), "[\\u{370}-\\u{3FF}]");
        // Negated block: the class is negated.
        assert_eq!(ready("\\P{IsBasicLatin}"), "[^\\u{0}-\\u{7F}]");
        // Inside a character class the ranges splice in directly.
        assert_eq!(ready("[\\p{IsBasicLatin}]"), "[\\u{0}-\\u{7F}]");
        assert_eq!(ready("[\\p{IsBasicLatin}x]"), "[\\u{0}-\\u{7F}x]");
        // A negated block inside a class splices its complement.
        assert_eq!(
            ready("[\\P{IsBasicLatin}]"),
            "[\\u{80}-\\u{D7FF}\\u{E000}-\\u{10FFFF}]"
        );
        // Surrogate-only blocks have no matchable code points: outside a
        // class they become a never-matching class, inside one a nested
        // never-matching class (splicing nothing would leave a class
        // made only of empty expansions as the invalid `[]`).
        assert_eq!(
            ready("\\p{IsHighSurrogates}"),
            "[^\\u{0}-\\u{D7FF}\\u{E000}-\\u{10FFFF}]"
        );
        assert_eq!(
            ready("[\\p{IsHighSurrogates}]"),
            "[[^\\u{0}-\\u{D7FF}\\u{E000}-\\u{10FFFF}]]"
        );
        assert_eq!(
            ready("\\P{IsHighSurrogates}"),
            "[\\u{0}-\\u{D7FF}\\u{E000}-\\u{10FFFF}]"
        );
        // An unknown block name is left untouched, so compilation fails
        // like .NET throws for it.
        assert_eq!(ready("\\p{IsNoSuchBlock}"), "\\p{IsNoSuchBlock}");
        // Non-block `\p{…}` (categories, scripts) pass through to the
        // `regex` crate unchanged.
        assert_eq!(ready("\\p{Lu}"), "\\p{Lu}");
        assert_eq!(ready("\\p{Greek}"), "\\p{Greek}");
    }

    #[test]
    fn ignores_escapes_and_character_classes() {
        // Escaped paren is literal text, not a group.
        assert_eq!(ready("a\\(?=b"), "a\\(?=b");
        // Lookahead syntax inside a class is literal text.
        assert_eq!(ready("[(?=x)]"), "[(?=x)]");
        // `]` right after `[` / `[^` is literal, not the class close.
        assert_eq!(ready("[]a]"), "[]a]");
        assert_eq!(ready("[^]a]"), "[^]a]");
        // Digit escapes inside a class are .NET octal escapes, not
        // backrefs: rewritten to the character they denote.
        assert_eq!(ready("[\\1]"), "[\\u{1}]");
    }

    #[test]
    fn strips_dotnet_comments() {
        assert_eq!(ready("a(?#note)b"), "ab");
        assert_eq!(ready("(?#only)"), "");
        // Unterminated comment is left for Regex::new to reject.
        assert_eq!(ready("a(?#note"), "a(?#note");
    }

    #[test]
    fn plain_patterns_pass_through() {
        assert_eq!(ready("notepad"), "notepad");
        assert_eq!(ready("(?i)note.*"), "(?i)note.*");
        assert_eq!(ready("(?:a|b)+"), "(?:a|b)+");
        assert_eq!(ready("a{2,3}"), "a{2,3}");
        assert_eq!(ready(""), "");
    }

    #[test]
    fn compile_user_regex_named_group_matches() {
        let re = match compile_user_regex("(?<w>not)epad", true) {
            UserRegex::Ready(re) => re,
            other => panic!(
                "unexpected outcome for named-group pattern: {}",
                describe(&other)
            ),
        };
        assert!(re.is_match("Notepad"));
        assert!(!re.is_match("wordpad"));
    }

    #[test]
    fn compile_user_regex_invalid_stays_invalid() {
        assert!(matches!(
            compile_user_regex("[", true),
            UserRegex::Invalid(_)
        ));
        assert!(matches!(
            compile_user_regex("(?<w>not)epad", true),
            UserRegex::Ready(_)
        ));
        // A lookahead is now a real (fancy) match, not "unsupported".
        assert!(matches!(
            compile_user_regex("a(?=b)", true),
            UserRegex::Fancy(_)
        ));
        // Unbalanced lookahead: invalid in .NET too.
        assert!(matches!(
            compile_user_regex("a(?=b", true),
            UserRegex::Invalid(_)
        ));
        // Balancing groups evaluate now; a pop of a group the pattern
        // never defines is invalid in .NET too (it throws), so it
        // takes the invalid path, not the unsupported one.
        assert!(matches!(
            compile_user_regex("(?<open>x)(?<close-open>y)", true),
            UserRegex::Balancing(_)
        ));
        assert!(matches!(
            compile_user_regex("(?<a-b>x)", true),
            UserRegex::Invalid(_)
        ));
        // `\G` now translates to `\A` and compiles (single-shot
        // `is_match` from 0 — see the module docs), instead of taking
        // the unsupported false branch.
        assert!(matches!(
            compile_user_regex("\\Gabc", true),
            UserRegex::Ready(_)
        ));
        // Conditionals are now real (fancy) matches, not "unsupported".
        // (The group must be defined before the conditional: a
        // conditional on an undefined group is invalid in .NET too, and
        // `fancy-regex` rejects it the same way.)
        assert!(matches!(
            compile_user_regex("(a)?(?(1)b|c)", true),
            UserRegex::Fancy(_)
        ));
        assert!(matches!(
            compile_user_regex("(?(?=x)xa|b)", true),
            UserRegex::Fancy(_)
        ));
        assert!(matches!(
            compile_user_regex("(?(1)a|b)", true),
            UserRegex::Invalid(_)
        ));
    }

    fn fancy_matches(pattern: &str, text: &str) -> bool {
        match compile_user_regex(pattern, true) {
            UserRegex::Fancy(re) => fancy_is_match(&re, text),
            other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
        }
    }

    #[test]
    fn compile_user_regex_fancy_matches_lookaround_and_backrefs() {
        // Positive lookahead: the gated text must follow.
        assert!(fancy_matches("foo(?=bar)", "foobar"));
        assert!(!fancy_matches("foo(?=bar)", "foobaz"));
        // Negative lookahead.
        assert!(fancy_matches("foo(?!bar)", "foobaz"));
        assert!(!fancy_matches("foo(?!bar)", "foobar"));
        // Lookbehind: the gated text must precede.
        assert!(fancy_matches("(?<=b)a", "ba"));
        assert!(!fancy_matches("(?<=b)a", "ca"));
        assert!(fancy_matches("(?<!b)a", "ca"));
        assert!(!fancy_matches("(?<!b)a", "ba"));
        // Numbered backreference: doubled word.
        assert!(fancy_matches(r"(\w)\1", "aa"));
        assert!(!fancy_matches(r"(\w)\1", "ab"));
        // Named backreference, both .NET spellings.
        assert!(fancy_matches(r"(?<w>ab)\k<w>", "abab"));
        assert!(fancy_matches(r"(?<w>ab)\k'w'", "abab"));
        assert!(!fancy_matches(r"(?<w>ab)\k<w>", "abac"));
        // Case-insensitive applies to the fancy engine too.
        assert!(fancy_matches("notepad(?= - x)", "Notepad - x"));
        assert!(!fancy_matches("notepad(?= - x)", "Notepad - y"));
    }

    #[test]
    fn compile_user_regex_fancy_atomic_group_semantics() {
        // `(?>bc|b)` commits to its first alternative: on "abc" the group
        // takes "bc", leaving no 'c' for the tail (and no backtracking
        // into the group to retry "b"), while "abcc" matches. This is
        // the `fancy-regex` docs' own example, and .NET agrees.
        assert!(!fancy_matches("^a(?>bc|b)c$", "abc"));
        assert!(fancy_matches("^a(?>bc|b)c$", "abcc"));
    }

    fn ready_matches(pattern: &str, text: &str) -> bool {
        match compile_user_regex(pattern, true) {
            UserRegex::Ready(re) => re.is_match(text),
            other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
        }
    }

    #[test]
    fn compile_user_regex_unicode_blocks_match() {
        // Greek letters are in Greek and Coptic (U+0370–U+03FF); 'a' is
        // Basic Latin, 'é' is Latin-1 Supplement.
        assert!(ready_matches("\\p{IsGreekandCoptic}", "α"));
        assert!(!ready_matches("\\p{IsGreekandCoptic}", "a"));
        assert!(ready_matches("\\p{IsBasicLatin}", "a"));
        assert!(!ready_matches("\\p{IsBasicLatin}", "é"));
        assert!(ready_matches("\\p{IsLatin-1Supplement}", "é"));
        assert!(!ready_matches("\\p{IsLatin-1Supplement}", "a"));
        // Negated block.
        assert!(ready_matches("\\P{IsBasicLatin}", "é"));
        assert!(!ready_matches("\\P{IsBasicLatin}", "a"));
        // Inside a character class.
        assert!(ready_matches("[\\p{IsGreekandCoptic}]+", "αβγ"));
        assert!(!ready_matches("[\\p{IsGreekandCoptic}]+", "abc"));
        // Surrogate-only blocks never match anything (valid UTF-8 has
        // no surrogates); their negation matches everything.
        assert!(!ready_matches("\\p{IsHighSurrogates}", "a"));
        assert!(ready_matches("\\P{IsHighSurrogates}", "a"));
        assert!(!ready_matches("[\\p{IsHighSurrogates}]", "a"));
        // An unknown block name is invalid in .NET too.
        assert!(matches!(
            compile_user_regex("\\p{IsNoSuchBlock}", true),
            UserRegex::Invalid(_)
        ));
    }

    #[test]
    fn compile_user_regex_fancy_conditionals_match() {
        // Positive-lookahead condition: the yes-branch runs at the same
        // position the assertion checked, the no-branch only when the
        // assertion is false. (The yes-branch must start where the
        // lookahead saw its text: `(?(?=x)xa|b)` on "xa".)
        assert!(fancy_matches("(?(?=x)xa|b)", "xa"));
        assert!(fancy_matches("(?(?=x)xa|b)", "xb"));
        assert!(!fancy_matches("(?(?=x)xa|b)", "xc"));
        // Negative-lookahead condition.
        assert!(fancy_matches("(?(?!x)a|xb)", "xb"));
        assert!(!fancy_matches("(?(?!x)a|xb)", "yb"));
        assert!(fancy_matches("(?(?!x)a|xb)", "xa"));
        // Lookbehind condition.
        assert!(fancy_matches("(?(?<=a)b|c)", "ab"));
        assert!(fancy_matches("(?(?<=a)b|c)", "c"));
        assert!(!fancy_matches("(?(?<=a)b|c)", "xb"));
        // A failing yes-branch never falls through to the no-branch:
        // at position 0 the assertion holds but "ab" fails on "ac",
        // and no later start position can match either.
        assert!(!fancy_matches("(?(?=a)ab|ac)", "ac"));
        assert!(fancy_matches("(?(?=a)ab|ac)", "ab"));
        // Group-number condition: the branch follows whether group 1
        // participated.
        assert!(fancy_matches("(a)?(?(1)b|c)", "ab"));
        assert!(fancy_matches("(a)?(?(1)b|c)", "c"));
        assert!(!fancy_matches("(a)?(?(1)b|c)", "a"));
        assert!(!fancy_matches("(a)?(?(1)b|c)", "b"));
        // Bare-name and angle-name conditions.
        assert!(fancy_matches("(?<w>a)?(?(w)b|c)", "ab"));
        assert!(fancy_matches("(?<w>a)?(?(w)b|c)", "c"));
        assert!(fancy_matches("(?<w>a)?(?(<w>)b|c)", "ab"));
        assert!(!fancy_matches("(?<w>a)?(?(w)b|c)", "a"));
        // No else branch: a false condition matches empty. (The
        // yes-branch runs at the same position the assertion checked,
        // so it must start where the lookahead saw its text.)
        assert!(fancy_matches("^x(?(?=y)yz)$", "x"));
        assert!(fancy_matches("^x(?(?=y)yz)$", "xyz"));
        assert!(!fancy_matches("^x(?(?=y)yz)$", "xz"));
    }

    fn balancing_matches(pattern: &str, text: &str) -> bool {
        match compile_user_regex(pattern, true) {
            UserRegex::Balancing(re) => re.is_match(text),
            other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
        }
    }

    #[test]
    fn evaluator_only_constructs_route_to_the_balancing_evaluator() {
        // Valid .NET neither engine evaluates faithfully; before
        // this routing they took the invalid-pattern path.
        for pat in [
            "(?n)(a)",
            "(?-n)(a)",
            "(?in:a)",
            "(?i-n:a)",
            r"^abc\Z",
            r"a\eb",
            r"a\cAb",
            r"a\0b",
            r"[\e]",
            r"[\cA-\cZ]",
            "(?<w>a)|(?<w>b)",
            "(?'w'a)|(?<w>b)",
            "(?P<w>a)|(?P<w>b)",
        ] {
            assert!(
                matches!(
                    translate_dotnet_pattern(pat),
                    TranslatedPattern::Balancing(_)
                ),
                "{pat:?} should route to the balancing evaluator"
            );
            assert_eq!(unsupported_dotnet_syntax(pat), None, "{pat:?}");
        }
        // Lookalikes keep their existing routing bit-for-bit: in a
        // class, after a backslash, in a comment, a single name
        // definition, and a conditional/backreference use of a name
        // are not evaluator-only constructs.
        assert_eq!(ready("[(?n)]"), "[(?n)]");
        assert_eq!(ready(r"\\Z"), r"\\Z");
        assert_eq!(ready(r"[\\e]"), r"[\\e]");
        // A comment ends at the first `)` (.NET too), so the
        // lookalikes inside it never route.
        assert_eq!(ready(r"(?#\Z)x"), "x");
        assert_eq!(ready(r"(?#(?n)x"), "x");
        assert_eq!(ready("(?i)abc"), "(?i)abc");
        assert_eq!(fancy(r"(?<w>a)\k<w>"), r"(?P<w>a)\k<w>");
        assert_eq!(fancy("(?<w>a)?(?(<w>)b|c)"), "(?P<w>a)?(?(<w>)b|c)");
    }

    #[test]
    fn compile_user_regex_explicit_capture_matches_like_dotnet() {
        // (?n): unnamed groups do not capture, named groups still
        // do, and numbering follows .NET (unnamed first, then
        // named) once (?-n) restores capturing.
        assert!(balancing_matches(r"^(?n)(a)(?<w>b)\k<w>$", "abb"));
        assert!(!balancing_matches(r"^(?n)(a)(?<w>b)\k<w>$", "aba"));
        assert!(balancing_matches(r"^(?n)(a)(?<w>b)(?-n)(c)\1$", "abcc"));
        assert!(!balancing_matches(r"^(?n)(a)(?<w>b)(?-n)(c)\1$", "abcb"));
        assert!(balancing_matches(r"^(?n:(a))(?<w>b)\k<w>$", "abb"));
        // With (?n) in force there is no group 1 to reference:
        // invalid in .NET too, not a silent match.
        assert!(matches!(
            compile_user_regex(r"(?n)(a)\1", true),
            UserRegex::Invalid(_)
        ));
    }

    #[test]
    fn compile_user_regex_evaluator_only_escapes_match_like_dotnet() {
        // \Z: end of text, or before a single final newline only.
        assert!(balancing_matches(r"^abc\Z", "abc"));
        assert!(balancing_matches(r"^abc\Z", "abc\n"));
        assert!(!balancing_matches(r"^abc\Z", "abc\n\n"));
        assert!(!balancing_matches(r"^abc\Z", "abcd"));
        // \e is ESC, \cA is U+0001, bare \0 is the null character,
        // in and out of a character class.
        assert!(balancing_matches(r"^a\eb$", "a\u{1b}b"));
        assert!(!balancing_matches(r"^a\eb$", "aeb"));
        assert!(balancing_matches(r"^[\e]$", "\u{1b}"));
        assert!(balancing_matches(r"^a\cAb$", "a\u{1}b"));
        assert!(balancing_matches(r"^[\cA-\cZ]$", "\u{1a}"));
        assert!(!balancing_matches(r"^[\cA-\cZ]$", "\u{1b}"));
        assert!(!balancing_matches(r"^[\cA-\cZ]$", "a"));
        assert!(balancing_matches(r"^a\0b$", "a\0b"));
        assert!(!balancing_matches(r"^a\0b$", "ab"));
    }

    #[test]
    fn compile_user_regex_duplicate_capture_names_match_like_dotnet() {
        // Both definitions share one group number / capture stack,
        // so the backreference reads whichever alternative matched.
        assert!(balancing_matches(r"^(?:(?<w>a)|(?<w>b))\k<w>$", "aa"));
        assert!(balancing_matches(r"^(?:(?<w>a)|(?<w>b))\k<w>$", "bb"));
        assert!(!balancing_matches(r"^(?:(?<w>a)|(?<w>b))\k<w>$", "ab"));
        assert!(!balancing_matches(r"^(?:(?<w>a)|(?<w>b))\k<w>$", "ba"));
        // A repeated group pushes every capture; the conditional
        // sees the shared stack.
        assert!(balancing_matches(
            r"^(?:(?<w>a)|(?<w>b))+(?(w)c|d)$",
            "abac"
        ));
        assert!(!balancing_matches(
            r"^(?:(?<w>a)|(?<w>b))+(?(w)c|d)$",
            "abad"
        ));
    }

    #[test]
    fn compile_user_regex_named_group_numbering_matches_like_dotnet() {
        // .NET numbers unnamed groups first (left to right), then
        // named groups, wherever they open; `fancy-regex` numbers
        // by opening paren and rejects a numbered backreference
        // outright when any named group is present. So a pattern
        // mixing a named group with `\1` used to take the
        // invalid-pattern path (error dialog, then the IF body
        // runs), and a numeric conditional silently tested the
        // wrong group. Both must evaluate with .NET numbering:
        // here `(y)` is group 1 and `(?<a>x)` is group 2.
        assert!(balancing_matches(r"^(?<a>x)(y)\1$", "xyy"));
        assert!(!balancing_matches(r"^(?<a>x)(y)\1$", "xyx"));
        assert!(balancing_matches(r"^(?<a>x)(y)\2$", "xyx"));
        assert!(!balancing_matches(r"^(?<a>x)(y)\2$", "xyy"));
        // A lone named group is group 1.
        assert!(balancing_matches(r"^(?<a>x) \1$", "x x"));
        assert!(!balancing_matches(r"^(?<a>x) \1$", "x y"));
        // Numeric conditional: group 1 is `(y)`, captured even
        // when the named group did not participate.
        assert!(balancing_matches(r"^(?<a>x)?(y)(?(1)z|w)$", "yz"));
        assert!(!balancing_matches(r"^(?<a>x)?(y)(?(1)z|w)$", "yw"));
        assert!(balancing_matches(r"^(?<a>x)?(y)(?(2)z|w)$", "yw"));
        assert!(!balancing_matches(r"^(?<a>x)?(y)(?(2)z|w)$", "yz"));
        // Lookalikes keep their existing routing: a numbered
        // backreference with no named group, a named backreference,
        // and a digit escape inside a class (an octal character
        // escape in .NET, never a backreference).
        assert_eq!(fancy(r"(x)\1"), r"(x)\1");
        assert_eq!(fancy(r"(?<a>x)\k<a>"), r"(?P<a>x)\k<a>");
        assert_eq!(ready(r"(?<a>x)[\1]"), r"(?P<a>x)[\u{1}]");
    }

    #[test]
    fn compile_user_regex_class_brackets_and_ampersands_match_like_dotnet() {
        // .NET has no nested-class union, POSIX classes or `&&`
        // intersection: an unescaped `[` inside a class is a
        // literal member (subtraction `-[` aside) and `&` is a
        // literal too. The `regex` crate reads all three as set
        // operations, so these patterns silently matched a
        // different language: `[a&&b]` was the empty intersection
        // (matching nothing, not even `a`), and `^[a[b]]$` /
        // `^[[:alpha:]]$` matched one character where .NET
        // requires the class character plus the trailing literal
        // `]`. They must evaluate with .NET class semantics.
        assert!(balancing_matches(r"^[a&&b]$", "a"));
        assert!(balancing_matches(r"^[a&&b]$", "&"));
        assert!(balancing_matches(r"^[a&&b]$", "b"));
        assert!(!balancing_matches(r"^[a&&b]$", "c"));
        assert!(balancing_matches(r"^[a[b]]$", "a]"));
        assert!(balancing_matches(r"^[a[b]]$", "[]"));
        assert!(balancing_matches(r"^[a[b]]$", "b]"));
        assert!(!balancing_matches(r"^[a[b]]$", "a"));
        assert!(balancing_matches(r"^[[:alpha:]]$", "a]"));
        assert!(balancing_matches(r"^[[:alpha:]]$", ":]"));
        assert!(!balancing_matches(r"^[[:alpha:]]$", "a"));
        assert!(!balancing_matches(r"^[[:alpha:]]$", "z"));
        // Escaped lookalikes keep their existing routing: `\[`
        // and `\&` are plain literals in both engines.
        assert_eq!(ready(r"[\[a]"), r"[\[a]");
        assert_eq!(ready(r"[a\&\&b]"), r"[a\&\&b]");
        assert_eq!(ready(r"\[a&&b]"), r"\[a&&b]");
    }

    #[test]
    fn compile_user_regex_dollar_matches_like_dotnet() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Ready(re) => re.is_match(text),
                UserRegex::Fancy(re) => fancy_is_match(&re, text),
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // Microsoft Learn, "Anchors": without Multiline, `$`
        // matches at the end of the string OR before a `\n` at
        // the end of the string (only one final newline). The
        // `regex` crate's `$` is end-of-haystack only, so the
        // Ready route missed a title/process name ending in a
        // newline; the fancy route (backreference here) too.
        assert!(eval_matches(r"^foo$", "foo"));
        assert!(eval_matches(r"^foo$", "foo\n"));
        assert!(!eval_matches(r"^foo$", "foo\n\n"));
        assert!(!eval_matches(r"^foo$", "foo\nbar"));
        assert!(eval_matches(r"^(foo)\1$", "foofoo\n"));
        assert!(!eval_matches(r"^(foo)\1$", "foofoo\n\n"));
        // The translation keeps the pattern on its existing
        // route — Ready stays linear, fancy stays fancy — so
        // the common anchored shape gains no step limit.
        assert_eq!(ready(r"^foo$"), r"^foo(?:\n?\z)");
        assert_eq!(fancy(r"^(foo)\1$"), r"^(foo)\1(?:\n?\z)");
        // Multiline `$` matches before any `\n` in .NET; that
        // combination routes to the evaluator, which is exact
        // for both anchor meanings, instead of translating.
        assert!(balancing_matches(r"(?m)^foo$", "foo\nbar"));
        assert!(balancing_matches(r"(?m)^foo$", "foo\n"));
        assert!(!balancing_matches(r"(?m)^foo$", "foobar"));
        // A multiline flag with no `$`, and a `$` lookalike in a
        // class, keep their existing routing.
        assert_eq!(ready(r"(?m)^foo"), r"(?m)^foo");
        assert_eq!(ready(r"^a[$]b$"), r"^a[$]b(?:\n?\z)");
        // A `$` inside a class or escaped is a literal, not an
        // anchor, and keeps matching only itself.
        assert!(eval_matches(r"^a[$]b$", "a$b"));
        assert!(eval_matches(r"^a\$b$", "a$b"));
        assert!(!eval_matches(r"^a[$]b$", "ab\n"));
    }

    #[test]
    fn compile_user_regex_class_backspace_and_empty_class_match_like_dotnet() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Ready(re) => re.is_match(text),
                UserRegex::Fancy(re) => fancy_is_match(&re, text),
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // Microsoft Learn, "Character Classes": inside a class
        // `\b` is the backspace character U+0008, not a word
        // boundary.
        assert!(eval_matches(r"^[\b]$", "\u{8}"));
        assert!(!eval_matches(r"^[\b]$", "b"));
        assert!(eval_matches(r"^([\b])\1$", "\u{8}\u{8}"));
        // A range endpoint, and the in-place rewrite that keeps
        // the pattern on its existing route.
        assert!(eval_matches(r"^[\b-\t]$", "\u{8}"));
        assert!(eval_matches(r"^[\b-\t]$", "\t"));
        assert!(!eval_matches(r"^[\b-\t]$", "\n"));
        assert_eq!(ready(r"^[\b]$"), r"^[\u{8}](?:\n?\z)");
        // .NET has no empty character class: a `]` right after
        // `[` or `[^` is a literal member, so `[^]` alone is
        // unterminated (invalid, as in .NET) while `[^]a]` is
        // the negated set {']', 'a'} and `[]a]` is {']', 'a'}.
        assert!(matches!(
            compile_user_regex(r"[^]", true),
            UserRegex::Invalid(_)
        ));
        assert!(eval_matches(r"^[^]a]$", "b"));
        assert!(!eval_matches(r"^[^]a]$", "]"));
        assert!(!eval_matches(r"^[^]a]$", "a"));
        assert!(eval_matches(r"^[]a]$", "]"));
        assert!(eval_matches(r"^[]a]$", "a"));
        assert!(!eval_matches(r"^[]a]$", "b"));
    }

    #[test]
    fn compile_user_regex_open_minimum_brace_is_literal_like_dotnet() {
        fn eval_matches(pattern: &str, text: &str) -> bool {
            match compile_user_regex(pattern, true) {
                UserRegex::Ready(re) => re.is_match(text),
                UserRegex::Fancy(re) => fancy_is_match(&re, text),
                UserRegex::Balancing(re) => re.is_match(text),
                other => panic!("{pattern:?} unexpectedly compiled as {}", describe(&other)),
            }
        }
        // Microsoft Learn, "Quantifiers": only `{n}`, `{n,}` and
        // `{n,m}` are quantifiers; `{,m}` has no minimum count,
        // so .NET reads the braces as literal text.
        assert!(eval_matches(r"^a{,2}$", "a{,2}"));
        assert!(!eval_matches(r"^a{,2}$", ""));
        assert!(!eval_matches(r"^a{,2}$", "a"));
        assert!(!eval_matches(r"^a{,2}$", "aa"));
        assert_eq!(ready(r"^a{,2}$"), r"^a\{,2}(?:\n?\z)");
        // A real quantifier keeps quantifying.
        assert!(eval_matches(r"^a{0,2}$", "aa"));
        assert!(!eval_matches(r"^a{0,2}$", "aaa"));
    }

    #[test]
    fn catastrophic_patterns_abort_instead_of_hanging() {
        // Nested quantifiers over a near-miss: both backtracking
        // engines hit their step budget and report no-match rather
        // than hanging playback (.NET would keep backtracking).
        let text = format!("{}b", "a".repeat(24));
        assert!(!balancing_matches(r"(?n)^(a+)+$", &text));
        assert!(!fancy_matches(r"^(a+)+\1$", &text));
        // The same shape on a matching text still matches.
        assert!(balancing_matches(r"(?n)^(a+)+$", &"a".repeat(24)));
    }

    #[test]
    fn step_limit_abort_warns_once_per_pattern_through_sink() {
        // A catastrophic pattern treated as no-match used to log
        // to stderr on EVERY evaluation — per candidate title /
        // process name and per WAIT poll — and never reach the
        // GUI. Playback now routes it through the warning sink
        // with a per-pattern key and a command-free message, so
        // the host gate (identity = key + message) dialogs once
        // however often it recurs; a matching evaluation warns
        // nothing.
        let text = format!("{}b", "a".repeat(24));
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        let fancy_pat = r"^(a+)+\1$";
        let UserRegex::Fancy(re) = compile_user_regex(fancy_pat, true) else {
            panic!("{fancy_pat:?} unexpectedly not fancy");
        };
        for _ in 0..2 {
            assert!(!fancy_is_match_warned(&re, &text, fancy_pat, Some(&sink)));
        }
        let balancing_pat = r"(?n)^(a+)+$";
        let UserRegex::Balancing(re) = compile_user_regex(balancing_pat, true) else {
            panic!("{balancing_pat:?} unexpectedly not balancing");
        };
        for _ in 0..2 {
            assert!(!re.is_match_warned(&text, Some(&sink)));
        }
        // Matching text: real answer, no warning.
        assert!(re.is_match_warned(&"a".repeat(24), Some(&sink)));
        let seen = warnings.borrow();
        assert_eq!(seen.len(), 4, "warnings: {seen:?}");
        assert_eq!(seen[0].0, format!("regex-match-aborted:{fancy_pat}"));
        assert_eq!(seen[0], seen[1], "identical key+message dedupes");
        assert_eq!(seen[2].0, format!("regex-match-aborted:{balancing_pat}"));
        assert_eq!(seen[2], seen[3], "identical key+message dedupes");
        assert!(seen.iter().all(|(_, m)| m.contains("treating as no match")));
    }

    #[test]
    fn pathological_nesting_is_invalid_or_unsupported_not_a_crash() {
        // Deeply nested groups in an evaluator-routed pattern:
        // invalid past the parser's depth bound, matching below it.
        let deep = format!("(?n){}a{}", "(".repeat(10_000), ")".repeat(10_000));
        assert!(matches!(
            compile_user_regex(&deep, true),
            UserRegex::Invalid(_)
        ));
        let nested = format!("(?n){}a{}", "(".repeat(100), ")".repeat(100));
        assert!(balancing_matches(&nested, "a"));
        // Deeply nested lookaround conditionals in the translator's
        // recursive fragment rewrite: unsupported, never a stack
        // overflow.
        let conditional = format!("{}x{}", "(?(?=x)".repeat(1_000), "|y)".repeat(1_000));
        assert!(matches!(
            compile_user_regex(&conditional, true),
            UserRegex::UnsupportedDotNet(_)
        ));
    }

    fn describe(outcome: &UserRegex) -> &'static str {
        match outcome {
            UserRegex::Ready(_) => "ready",
            UserRegex::Fancy(_) => "fancy",
            UserRegex::Balancing(_) => "balancing",
            UserRegex::UnsupportedDotNet(_) => "unsupported",
            UserRegex::Invalid(_) => "invalid",
        }
    }
}
