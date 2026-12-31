//! Input / clipboard commands — ports of `MouseCommand`, `KeyboardCommand`
//! and `DelayCommand` plus `TypeTextCommand`,
//! `TypeDateCommand`, `TypeEnvirVar`, `SetClipboardCommand`,
//! `IncrementClpbrdCommand`, `PasteCommand` and `ClearClipboardCommand`
//!, including the `ClipboardHelper` snapshot/set/restore
//! dance they share.

use rand::Rng;

use crate::clipboard::{
    empty_clipboard, increment_clipboard_stoppable, paste, set_clipboard_value_stoppable,
    type_text_via_clipboard,
};
use crate::command::{
    escape_text, escape_text_last_field, escape_text_middle_field,
    middle_field_needs_sacrificial_tail, pause_execution, raw_last_field, CommandContext,
    CommandKind, ItemColor, MacroCommand,
};
use crate::primitives::{key_name_by_vk, CoordinatesMode, KeyboardEventType, MouseEventCodes};

// ---------- .NET date format -> chrono ----------

/// Port of `DateTime.Now.ToString(format)` for the .NET custom date/time
/// format subset: runs of the reserved letters (`d f F g h H K m M s t y
/// z`) are specifiers (`yyyy`, `MM`, `dd`, `hh`, `mm`, `ss`, `tt`, `ddd`,
/// `MMMM`, `fff`, `zzz`, `K`), `"..."`/`'...'` are quoted literals, `%x`
/// forces the single-character specifier `x` and `\x` is the literal
/// character `x`; every other character (including non-reserved
/// letters such as the `T`/`Z` of an ISO pattern) is copied literally.
fn format_local_now(format: &str) -> String {
    let now = chrono::Local::now();
    // .NET checks for a standard (single-character) format specifier —
    // and the empty string, which is the "G" general date/time pattern —
    // BEFORE custom specifier parsing. Single 'd' is therefore the short
    // date "M/d/yyyy", not the day-of-month custom specifier, and any
    // other single character ("H", "-", " ") is a FormatException.
    // Length is measured in UTF-16 code units, so a single astral
    // character is a two-unit custom format (a literal).
    let standard_char = if format.is_empty() {
        Some('G')
    } else if format.encode_utf16().count() == 1 {
        format.chars().next()
    } else {
        None
    };
    if let Some(c) = standard_char {
        if let Some(out) = dotnet_standard_format(c, &now) {
            return out;
        }
        dotnet_format_exception();
    }
    // Specifiers chrono cannot express ('t' single-char, 'z'/'zz'
    // offsets, 'K', fraction digits, year widths) are emitted as
    // private-use sentinels and expanded against `now`. Pick a
    // sentinel character absent from the format so a literal
    // private-use character in the format cannot be mistaken for
    // one. The pool spans all three private-use areas: a format
    // containing every BMP private-use character (pasted symbol
    // tables do) must not fall back to a character the format
    // already uses, or literal text shaped like a marker would be
    // expanded as if it were a specifier.
    let present: std::collections::HashSet<char> = format.chars().collect();
    let sentinel_char = ('\u{E000}'..='\u{F8FF}')
        .chain('\u{F0000}'..='\u{FFFFD}')
        .chain('\u{100000}'..='\u{10FFFD}')
        .find(|c| !present.contains(c))
        .unwrap_or('\u{E000}');
    let mut out = now
        .format(&dotnet_to_chrono_format(format, sentinel_char))
        .to_string();
    if out.contains(sentinel_char) {
        out = expand_format_sentinels(&out, &now, sentinel_char);
    }
    out
}

/// .NET standard date/time format specifiers — a single-character format
/// string (or the empty string, aliased to "G") is resolved through the
/// culture's `DateTimeFormatInfo` patterns BEFORE custom-specifier
/// parsing. Implemented against the en-US patterns (the app's effective
/// culture): `d`="M/d/yyyy", `D`="dddd, MMMM d, yyyy",
/// `t`="h:mm tt", `T`="h:mm:ss tt", `m`/`M`="MMMM d",
/// `y`/`Y`="MMMM yyyy", `f` = D + " " + t, `g` = d + " " + t,
/// `G` = d + " " + T, `F`/`U` = FullDateTimePattern "dddd, MMMM dd,
/// yyyy h:mm:ss tt" (`U` formats the UTC-converted value), `s`/`u`/`r`/`o`
/// are the invariant aliases. Returns `None` for chars that are not
/// standard specifiers so the caller falls back to custom parsing.
fn dotnet_standard_format<Tz>(c: char, now: &chrono::DateTime<Tz>) -> Option<String>
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    use chrono::{Datelike, Timelike};

    fn am_pm(hour: u32) -> &'static str {
        if hour < 12 {
            "AM"
        } else {
            "PM"
        }
    }
    fn hour12(hour: u32) -> u32 {
        match hour % 12 {
            0 => 12,
            h => h,
        }
    }

    let weekday = || now.format("%A").to_string();
    let weekday_abbr = || now.format("%a").to_string();
    let month = || now.format("%B").to_string();
    let month_abbr = || now.format("%b").to_string();
    let year4 = format!("{:04}", now.year());
    let (y, mo, d) = (now.year(), now.month(), now.day());
    let (hh, mi, ss) = (now.hour(), now.minute(), now.second());
    let h12 = hour12(hh);
    let ap = am_pm(hh);

    // en-US ShortDatePattern "M/d/yyyy" (unpadded month/day).
    let short_date = || format!("{}/{}", mo, d) + "/" + &format!("{year4}");
    // en-US LongDatePattern "dddd, MMMM d, yyyy" (unpadded day).
    let long_date = || format!("{}, {} {}, {}", weekday(), month(), d, year4);
    // en-US ShortTimePattern "h:mm tt" / LongTimePattern "h:mm:ss tt".
    let short_time = || format!("{h12}:{mi:02} {ap}");
    let long_time = || format!("{h12}:{mi:02}:{ss:02} {ap}");
    // en-US FullDateTimePattern "dddd, MMMM dd, yyyy h:mm:ss tt"
    // (padded day — differs from D + " " + T on days 1-9).
    let full_date_time = || {
        format!(
            "{}, {} {:02}, {} {}:{:02}:{:02} {}",
            weekday(),
            month(),
            d,
            year4,
            h12,
            mi,
            ss,
            ap
        )
    };

    let out = match c {
        'd' => short_date(),
        'D' => long_date(),
        't' => short_time(),
        'T' => long_time(),
        'f' => format!("{} {}", long_date(), short_time()),
        'F' => full_date_time(),
        'g' => format!("{} {}", short_date(), short_time()),
        'G' => format!("{} {}", short_date(), long_time()),
        'm' | 'M' => format!("{} {}", month(), d),
        'y' | 'Y' => format!("{} {}", month(), year4),
        // Round-trip "yyyy-MM-ddTHH:mm:ss.fffffffK" — 'K' is the local
        // offset "+hh:mm" (chrono %:z always emits the minutes).
        'o' | 'O' => format!(
            "{y:04}-{mo:02}-{d:02}T{hh:02}:{mi:02}:{ss:02}.{:07}{}",
            now.nanosecond() / 100,
            now.format("%:z")
        ),
        // RFC1123 "ddd, dd MMM yyyy HH:mm:ss 'GMT'" — DateTime keeps the
        // local clock time with a literal GMT (no UTC conversion).
        'r' | 'R' => format!(
            "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
            weekday_abbr(),
            d,
            month_abbr(),
            year4,
            hh,
            mi,
            ss
        ),
        // Sortable "yyyy-MM-ddTHH:mm:ss" (invariant alias).
        's' => format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mi:02}:{ss:02}"),
        // Universal sortable "yyyy-MM-dd HH:mm:ssZ" — local time, literal Z.
        'u' => format!("{y:04}-{mo:02}-{d:02} {hh:02}:{mi:02}:{ss:02}Z"),
        // Universal full = FullDateTimePattern on the UTC-converted value.
        'U' => return dotnet_standard_format('F', &now.with_timezone(&chrono::Utc)),
        _ => return None,
    };
    Some(out)
}

/// Sentinel token wrapping: `<sentinel><kind><sentinel>`, where the
/// sentinel character is a private-use char absent from the format.
fn sentinel(kind: &str, sentinel_char: char) -> String {
    format!("{sentinel_char}{kind}{sentinel_char}")
}

fn expand_format_sentinels(
    out: &str,
    now: &chrono::DateTime<chrono::Local>,
    sentinel_char: char,
) -> String {
    use chrono::Datelike;

    // Fixed-kind values, computed once. 'K' on a local value is
    // always the signed ±hh:mm offset — "+00:00" at a zero
    // offset, never "Z" (that is UTC kind only). 'f'..'fffffff' =
    // n fractional digits, no decimal point. 'F'..'FFFFFFF' = up to
    // n most-significant fraction digits with trailing zeros
    // dropped (empty when the fraction is zero); when an 'F'
    // emits nothing, a '.' immediately before it is removed too
    // ("ss.FFF" at a zero fraction types no decimal point). 'y' =
    // unpadded two-digit year; 'yyy'+ = full year zero-padded to
    // at least the run length (run lengths are unbounded, so the
    // width rides inside the marker).
    let fixed: [(&str, String); 11] = [
        ("t1", {
            let p = now.format("%p").to_string();
            p.chars().next().unwrap_or('A').to_string()
        }),
        (
            "z1",
            dotnet_offset_hours(now.offset().local_minus_utc(), false),
        ),
        (
            "z2",
            dotnet_offset_hours(now.offset().local_minus_utc(), true),
        ),
        ("K1", now.format("%:z").to_string()),
        ("f1", frac_digits(now, 1)),
        ("f2", frac_digits(now, 2)),
        ("f3", frac_digits(now, 3)),
        ("f4", frac_digits(now, 4)),
        ("f5", frac_digits(now, 5)),
        ("f6", frac_digits(now, 6)),
        ("f7", frac_digits(now, 7)),
    ];
    let frac_trimmed: [String; 7] =
        std::array::from_fn(|i| frac_most_significant(now, i as u32 + 1));

    // Single left-to-right pass: rescanning from the start for
    // every marker made expansion quadratic in the number of
    // 'F'/'y' specifiers, so a long pasted format could stall
    // playback (formatting runs inside the clipboard dance, past
    // the stop checks). A sentinel that does not wrap a known
    // kind is copied verbatim.
    let mut result = String::with_capacity(out.len());
    let mut rest = out;
    while let Some(pos) = rest.find(sentinel_char) {
        result.push_str(&rest[..pos]);
        let after = &rest[pos + sentinel_char.len_utf8()..];
        let Some(end) = after.find(sentinel_char) else {
            result.push(sentinel_char);
            rest = after;
            continue;
        };
        let kind = &after[..end];
        let value: Option<String> = if let Some((_, v)) = fixed.iter().find(|(k, _)| *k == kind) {
            Some(v.clone())
        } else if kind.len() == 2
            && kind.starts_with('F')
            && matches!(kind.as_bytes()[1], b'1'..=b'7')
        {
            Some(frac_trimmed[(kind.as_bytes()[1] - b'1') as usize].clone())
        } else if let Some(width) = kind.strip_prefix('Y') {
            width.parse::<usize>().ok().filter(|&n| n >= 1).map(|n| {
                if n == 1 {
                    (now.year().rem_euclid(100)).to_string()
                } else {
                    format!("{:0width$}", now.year(), width = n)
                }
            })
        } else {
            None
        };
        match value {
            Some(v) => {
                if v.is_empty() && kind.starts_with('F') && result.ends_with('.') {
                    result.pop();
                }
                result.push_str(&v);
                rest = &after[end + sentinel_char.len_utf8()..];
            }
            None => {
                result.push(sentinel_char);
                rest = after;
            }
        }
    }
    result.push_str(rest);
    result
}

/// .NET 'F' specifiers: first `n` digits of the 9-digit nanosecond
/// fraction with trailing zeros trimmed; empty string when all zero.
fn frac_most_significant(now: &chrono::DateTime<chrono::Local>, n: u32) -> String {
    use chrono::Timelike;
    let frac = format!("{:09}", now.nanosecond());
    frac[..n as usize].trim_end_matches('0').to_string()
}

/// .NET 'f' run: exactly `n` most-significant fractional-second digits.
fn frac_digits(now: &chrono::DateTime<chrono::Local>, n: u32) -> String {
    use chrono::Timelike;
    let digits = now.nanosecond() / 10u32.pow(9 - n);
    format!("{digits:0width$}", width = n as usize)
}

/// .NET `z`/`zz`: sign + offset hours only (unpadded / zero-padded).
/// The minute component of a half-hour offset is dropped; only
/// `zzz`+ shows hh:mm.
fn dotnet_offset_hours(secs: i32, pad_hour: bool) -> String {
    let sign = if secs < 0 { '-' } else { '+' };
    let h = secs.unsigned_abs() / 3600;
    if pad_hour {
        format!("{sign}{h:02}")
    } else {
        format!("{sign}{h}")
    }
}

fn dotnet_to_chrono_format(fmt: &str, sentinel_char: char) -> String {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '"' | '\'' => {
                // Quoted literal until the matching quote (an empty
                // pair emits nothing; a doubled quote is two adjacent
                // literals, not an escaped quote). A backslash inside
                // escapes the next character, including the quote
                // itself. An unterminated quote is a FormatException.
                let quote = c;
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    match chars[i] {
                        ch if ch == quote => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        '\\' => match chars.get(i + 1) {
                            Some(&next) => {
                                push_literal(&mut out, next);
                                i += 2;
                            }
                            None => dotnet_format_exception(),
                        },
                        ch => {
                            push_literal(&mut out, ch);
                            i += 1;
                        }
                    }
                }
                if !closed {
                    dotnet_format_exception();
                }
            }
            '%' => {
                // `%x` forces the single-character custom specifier
                // `x` ("%d" = day-of-month, where a bare "d" would be
                // the standard short-date pattern). A following
                // character that is not a specifier is copied
                // literally ("%q" -> "q"); "%%", a trailing '%', and
                // "%'"/"%\""/"%\\" (which recurse into an unterminated
                // quote/escape) are FormatExceptions.
                match chars.get(i + 1) {
                    Some(&next) if is_reserved_specifier(next) => {
                        out.push_str(&chrono_specifier(next, 1, sentinel_char));
                        i += 2;
                    }
                    Some(&next @ (':' | '/')) => {
                        push_literal(&mut out, next);
                        i += 2;
                    }
                    Some(&next) if !matches!(next, '%' | '\'' | '"' | '\\') => {
                        push_literal(&mut out, next);
                        i += 2;
                    }
                    _ => dotnet_format_exception(),
                }
            }
            '\\' => {
                // `\x` is the literal character `x` (so `\d` types "d"
                // and `\\` types a backslash). A trailing '\' with
                // nothing to escape is a FormatException.
                match chars.get(i + 1) {
                    Some(&next) => {
                        push_literal(&mut out, next);
                        i += 2;
                    }
                    None => dotnet_format_exception(),
                }
            }
            _ if is_reserved_specifier(c) => {
                let mut j = i;
                while j < chars.len() && chars[j] == c {
                    j += 1;
                }
                out.push_str(&chrono_specifier(c, j - i, sentinel_char));
                i = j;
            }
            _ => {
                // Every other character — including non-reserved
                // letters like 'T', 'Z', 'e', 'k', 'G' — is copied to
                // the result unchanged.
                push_literal(&mut out, c);
                i += 1;
            }
        }
    }
    out
}

/// The letters .NET reserves as custom date/time specifiers. All
/// other letters are literal text in a custom format.
fn is_reserved_specifier(c: char) -> bool {
    matches!(
        c,
        'd' | 'f' | 'F' | 'g' | 'h' | 'H' | 'K' | 'm' | 'M' | 's' | 't' | 'y' | 'z'
    )
}

/// Escape a literal char for chrono's `format` (`%` is the only sigil).
fn push_literal(out: &mut String, c: char) {
    if c == '%' {
        out.push_str("%%");
    } else {
        out.push(c);
    }
}

/// Panic with .NET's `FormatException` message — playback's
/// `catch_unwind` turns this into the same "execution error" dialog
/// .NET shows before continuing to the next command.
fn dotnet_format_exception() -> ! {
    panic!("Input string was not in a correct format.")
}

/// Map one .NET format-specifier run (`c` repeated `n` times) to chrono.
/// Returns an owned String because some specifiers ('f' run length, the
/// sentinel tokens) are not `'static`. Extra repeats past the longest
/// documented form keep that form (e.g. "HHH" is still the two-digit
/// hour, "MMMMM" the full month name) instead of throwing; only the
/// fraction specifiers 'f'/'F' throw past seven repeats.
fn chrono_specifier(c: char, n: usize, sentinel_char: char) -> String {
    match c {
        // .NET 'y' = unpadded two-digit year, 'yy' = zero-padded
        // two-digit year, 'yyy'+ = full year zero-padded to at least
        // the run length (chrono has no such widths — sentinel path).
        'y' => {
            if n == 2 {
                "%y".to_string()
            } else {
                sentinel(&format!("Y{n}"), sentinel_char)
            }
        }
        'M' => match n {
            1 => "%-m".to_string(),
            2 => "%m".to_string(),
            3 => "%b".to_string(),
            _ => "%B".to_string(),
        },
        'd' => match n {
            1 => "%-d".to_string(),
            2 => "%d".to_string(),
            3 => "%a".to_string(),
            _ => "%A".to_string(),
        },
        'H' => {
            if n == 1 {
                "%-H".to_string()
            } else {
                "%H".to_string()
            }
        }
        'h' => {
            if n == 1 {
                "%-I".to_string()
            } else {
                "%I".to_string()
            }
        }
        'm' => {
            if n == 1 {
                "%-M".to_string()
            } else {
                "%M".to_string()
            }
        }
        's' => {
            if n == 1 {
                "%-S".to_string()
            } else {
                "%S".to_string()
            }
        }
        // .NET 'f'..'fffffff' = exactly n fractional digits, no decimal
        // point (chrono's `%.Nf` always emits the point, so this goes
        // through the sentinel path); 8+ repeats are a FormatException.
        'f' => {
            if n > 7 {
                dotnet_format_exception()
            } else {
                sentinel(&format!("f{n}"), sentinel_char)
            }
        }
        // .NET 'F'..'FFFFFFF' = up to n most-significant fraction digits,
        // trailing zeros dropped (empty at zero fraction).
        'F' => {
            if n > 7 {
                dotnet_format_exception()
            } else {
                sentinel(&format!("F{n}"), sentinel_char)
            }
        }
        // .NET 't' = "A"/"P", 'tt'+ = "AM"/"PM".
        't' => {
            if n == 1 {
                sentinel("t1", sentinel_char)
            } else {
                "%p".to_string()
            }
        }
        // .NET 'K' consumes one character at a time (the signed
        // ±hh:mm offset of a local value), so a run emits it per
        // character: "KK" is the offset twice.
        'K' => sentinel("K1", sentinel_char).repeat(n),
        'z' => match n {
            1 => sentinel("z1", sentinel_char),
            2 => sentinel("z2", sentinel_char),
            _ => "%:z".to_string(),
        },
        // .NET 'g' with any number of repeats is the era name; the
        // Gregorian calendar yields "A.D." (chrono has no era item,
        // so it is emitted as literal text).
        'g' => "A.D.".to_string(),
        // Unreachable: callers only pass reserved specifiers.
        _ => dotnet_format_exception(),
    }
}

// ---------- DELAY (DelayCommand) ----------

/// Speed-scale a DELAY payload. `Math.Round` is banker's rounding —
/// `round_ties_even` matches. Small delays at the fastest speed
/// round down to the `pause_execution` <=2ms no-op (9ms at
/// coefficient 1.3^-5 scales to 2ms); that is the specified
/// arithmetic, not a separate floor.
fn scaled_delay_ms(pause_in_milliseconds: i32, coefficient: f64) -> f64 {
    (pause_in_milliseconds as f64 * coefficient).round_ties_even()
}

/// Split a speed-scaled delay into the i32 chunks `ctx.pause` accepts,
/// preserving the total. Non-positive or in-range values stay a single
/// chunk (including the exact value, so `pause_execution`'s <=2ms no-op
/// and negative-value handling are unchanged); a non-finite scaled
/// value (only reachable with a nonsensical coefficient) degrades to
/// the old saturating cast.
fn delay_pause_chunks(scaled_ms: f64) -> Vec<i32> {
    if !scaled_ms.is_finite() || scaled_ms <= i32::MAX as f64 {
        return vec![scaled_ms as i32];
    }
    // The largest legitimate scaled value is a near-i32::MAX delay at
    // the slowest coefficient (1.3^4 ~= 2.86), i.e. under 3 chunks.
    // Cap the total there so a nonsensical scaled value can never
    // make this allocate an unbounded chunk list.
    let mut remaining = (scaled_ms as i64).min(i32::MAX as i64 * 3);
    let mut chunks = Vec::new();
    while remaining > 0 {
        let chunk = remaining.min(i32::MAX as i64);
        chunks.push(chunk as i32);
        remaining -= chunk;
    }
    chunks
}

/// The `(base_ms, randomize_ms)` pauses a DELAY performs. The
/// randomize add-on is NOT speed-scaled and normally rides on the
/// single base chunk. When the scaled base needs several i32
/// chunks the first chunk is i32::MAX, so riding there would
/// saturate inside `pause_execution` and silently drop the whole
/// random component; it gets its own trailing pause instead,
/// preserving the total distribution. The same saturation bites
/// a single chunk close enough to i32::MAX that base + draw
/// (draw < randomize_ms) passes it, so that case splits too. A
/// negative randomize is an error the pause raises before
/// sleeping, so it rides the FIRST chunk even in a multi-chunk
/// plan — trailing it would only report the invalid value after
/// the whole base delay had elapsed.
fn delay_pause_plan(scaled_ms: f64, randomize_ms: i32) -> Vec<(i32, i32)> {
    let chunks = delay_pause_chunks(scaled_ms);
    if chunks.len() == 1 {
        let chunk = chunks[0];
        if randomize_ms > 0 && i64::from(chunk) + i64::from(randomize_ms) - 1 > i64::from(i32::MAX)
        {
            return vec![(chunk, 0), (0, randomize_ms)];
        }
        return vec![(chunk, randomize_ms)];
    }
    let mut plan: Vec<(i32, i32)> = chunks.into_iter().map(|chunk| (chunk, 0)).collect();
    if randomize_ms < 0 {
        plan[0].1 = randomize_ms;
    } else if randomize_ms != 0 {
        plan.push((0, randomize_ms));
    }
    plan
}

/// Port of `DelayCommand` — `'DELAY : <ms> [: 1 : <randMs>]'`, gray row.
pub struct DelayCommand {
    pub pause_in_milliseconds: i32,
    pub randomize: bool,
    pub randomize_milliseconds: i32,
}

impl MacroCommand for DelayCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        let mut coefficient = ctx.settings.speed_coefficient();
        // Specified <30ms speedup quirk: at playback speeds below 1.0 a short
        // delay between two keyboard commands (or two non-Move mouse
        // commands) keeps its full duration so the keys/mouse events don't
        // blur together.
        if ctx.index > 0
            && ctx.index + 1 < ctx.command_count()
            && coefficient < 1.0
            && self.pause_in_milliseconds < 30
        {
            let prev = ctx.index - 1;
            let next = ctx.index + 1;
            let both_keyboard = ctx.command_kind(prev) == Some(CommandKind::Keyboard)
                && ctx.command_kind(next) == Some(CommandKind::Keyboard);
            let both_mouse = ctx.command_kind(prev) == Some(CommandKind::Mouse)
                && ctx.command_kind(next) == Some(CommandKind::Mouse)
                && ctx.mouse_event_code(prev) != Some(MouseEventCodes::Move)
                && ctx.mouse_event_code(next) != Some(MouseEventCodes::Move);
            if both_keyboard || both_mouse {
                coefficient = 1.0;
            }
        }
        // Keep the scaled value wide: at a coefficient above 1 a delay
        // near i32::MAX scales past i32, and a plain `as i32` cast
        // saturates, silently shortening playback. Pause in i32 chunks
        // instead (see `delay_pause_plan` for the randomize add-on).
        let scaled = scaled_delay_ms(self.pause_in_milliseconds, coefficient);
        // Ignore-timeouts collapses the whole DELAY: the randomize
        // add-on is part of the same timeout, so it must not still
        // wait out a random draw while the setting promises
        // superfast playback. (The bracketed <30ms quirk above is
        // a separate pinned interaction and still applies.)
        let randomize_ms = if self.randomize && !ctx.settings.playback_ignore_timeouts {
            self.randomize_milliseconds
        } else {
            0
        };
        for (chunk, randomize_ms) in delay_pause_plan(scaled, randomize_ms) {
            // Frozen while paused: the wait IS the command, so a
            // pause landing mid-DELAY must preserve the remaining
            // time instead of expiring behind the "Paused" status
            // (same freeze the WAIT deadlines already have).
            ctx.pause_frozen(chunk, randomize_ms);
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "DELAY"
    }

    fn describe(&self) -> Vec<String> {
        vec!["DELAY".to_string(), self.pause_in_milliseconds.to_string()]
    }

    fn item_color(&self) -> ItemColor {
        ItemColor::Gray
    }

    fn is_delay_command(&self) -> bool {
        true
    }

    fn delay_milliseconds(&self) -> Option<i32> {
        Some(self.pause_in_milliseconds)
    }

    fn set_delay_milliseconds(&mut self, milliseconds: i32) {
        self.pause_in_milliseconds = milliseconds;
    }

    fn to_line(&self) -> String {
        let mut s = format!("DELAY : {}", self.pause_in_milliseconds);
        if self.randomize {
            s += &format!(" : 1 : {}", self.randomize_milliseconds);
        }
        s
    }

    fn delay_prefix_ms(&self) -> Option<i32> {
        // Only a plain positive delay folds into `"<ms> : <line>"`; a
        // randomize flag or ms <= 0 has no prefix equivalent (`0 : X`
        // consumes the prefix without emitting a delay).
        if self.randomize || self.pause_in_milliseconds <= 0 {
            None
        } else {
            Some(self.pause_in_milliseconds)
        }
    }

    // ---- EditDelayForm dialog accessors (batch 1) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Delay(
            crate::command::DelayDialogFields {
                pause_in_milliseconds: self.pause_in_milliseconds,
                randomize: self.randomize,
                randomize_milliseconds: self.randomize_milliseconds,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Delay(f) = fields {
            self.pause_in_milliseconds = f.pause_in_milliseconds;
            self.randomize = f.randomize;
            self.randomize_milliseconds = f.randomize_milliseconds;
        }
    }
}

// ---------- MOUSE (MouseCommand) ----------

/// Port of `MouseCommand` — `'Mouse : X : Y : Event : WheelDelta : useCurXY
/// : randCoords'`, green row. X/Y carry `R`/`C` mode prefixes on disk.
pub struct MouseCommand {
    pub mouse_x: i32,
    pub mouse_y: i32,
    /// `MouseEventCodes::Click`/`RightClick` are the synthetic down+up pair.
    pub mouse_event_code: MouseEventCodes,
    /// Only meaningful for `Wheel`/`HorizontalWheel`; serialized raw and
    /// multiplied by 120 (WHEEL_DELTA) at playback.
    pub wheel_delta: i32,
    /// `UseCurrentPositionIgnoreXY` — skip positioning entirely.
    pub use_current_position_ignore_xy: bool,
    pub coordinates_mode: CoordinatesMode,
    pub randomize_coordinates_by: i32,
}

impl Default for MouseCommand {
    fn default() -> Self {
        Self {
            mouse_x: 0,
            mouse_y: 0,
            mouse_event_code: MouseEventCodes::Click,
            wheel_delta: 0,
            use_current_position_ignore_xy: false,
            coordinates_mode: CoordinatesMode::Absolute,
            randomize_coordinates_by: 0,
        }
    }
}

impl MacroCommand for MouseCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        const WHEEL_DELTA: i32 = 120;
        // A stop that landed before this command was dispatched
        // must not still move the cursor or inject the button
        // event, like SET/CLEAR CLIPBOARD. A skipped button-up
        // is safe: the stop cleanup releases anything the
        // held-input registry still tracks.
        if ctx.playback.is_stopped() {
            return None;
        }
        if !self.use_current_position_ignore_xy {
            let (mut x, mut y) = (self.mouse_x, self.mouse_y);
            if self.randomize_coordinates_by != 0 {
                // `random.Next(n * 2) - n` per axis with unchecked int
                // math: `n*2` wraps, `Next` throws only when the wrapped
                // span is negative, and the subtract/adds wrap. That
                // makes extreme negatives (n <= -2^30-1, excluding
                // i32::MIN) SUCCEED with a wrapped span where a naive
                // `-n..n` range would panic — replicate exactly.
                let n = self.randomize_coordinates_by;
                let span = n.wrapping_mul(2);
                if span < 0 {
                    panic!("RandomizeCoordinatesBy value is out of range.");
                }
                let mut rng = rand::rng();
                // Next(0) returns 0; Next(span>0) -> [0, span); the
                // `- n` subtract and the coord adds are unchecked wraps.
                let rx = if span == 0 {
                    0
                } else {
                    rng.random_range(0..span)
                };
                let ry = if span == 0 {
                    0
                } else {
                    rng.random_range(0..span)
                };
                x = x.wrapping_add(rx.wrapping_sub(n));
                y = y.wrapping_add(ry.wrapping_sub(n));
            }
            match self.coordinates_mode {
                CoordinatesMode::RelativeToForegroundWnd => {
                    // `MouseCommand`: no foreground window -> absolute
                    // move; `GetWindowRect` failure -> NO move at all.
                    // The rect query can block (portal/window-server
                    // round trip), so a stop landing inside it must
                    // not still move the cursor afterwards.
                    match ctx.host.foreground_window_rect_strict() {
                        _ if ctx.playback.is_stopped() => {}
                        None => ctx.host.set_cursor_pos(x, y),
                        Some(None) => {}
                        Some(Some(rect)) => ctx
                            .host
                            .set_cursor_pos(rect.left.wrapping_add(x), rect.top.wrapping_add(y)),
                    }
                }
                CoordinatesMode::RelativeToCurrentMousePosition => {
                    match ctx.host.get_cursor_pos() {
                        Some(cur) => {
                            // The cursor query works: a later loss
                            // of it warns again instead of staying
                            // latched for the host's lifetime. The
                            // re-arm stands even when a stop landed
                            // during the query — the cursor was
                            // observed — but the move itself must
                            // not run after the abort.
                            ctx.host
                                .forget_backend_warning_key("relative-mouse-cursor-unknown");
                            if !ctx.playback.is_stopped() {
                                ctx.host
                                    .set_cursor_pos(cur.0.wrapping_add(x), cur.1.wrapping_add(y));
                            }
                        }
                        None if !ctx.playback.is_stopped() => {
                            // The host cannot query the cursor (Wayland
                            // portal before the first injected move,
                            // headless, a failed query). Anchoring the
                            // offset at (0, 0) teleported the cursor to
                            // the screen corner, where a following
                            // click landed. Skip the move instead —
                            // the button event below still runs at the
                            // real cursor, like the foreground-window
                            // arm when its rect query fails — and queue
                            // a one-time warning so the degradation is
                            // visible in the GUI, not just stderr. A
                            // stop landing during the query stays
                            // silent instead (the arm below): the
                            // aborted command must not dialog the
                            // user, nor consume the one-time dedup
                            // slot a later unstopped run needs.
                            ctx.host.queue_backend_warning(
                                "relative-mouse-cursor-unknown",
                                "Mouse move relative to the current cursor \
                                 position is unavailable on this host (the \
                                 cursor position cannot be queried) — the \
                                 move was skipped"
                                    .to_string(),
                            );
                        }
                        None => {}
                    }
                }
                CoordinatesMode::Absolute => ctx.host.set_cursor_pos(x, y),
            }
        }

        // The positioning above can block (cursor/rect query,
        // portal move injection); a stop landing inside it must
        // not still trail the button/wheel event after the
        // abort. A skipped button-up is safe for the same
        // registry-cleanup reason as the entry check.
        if ctx.playback.is_stopped() {
            return None;
        }

        match self.mouse_event_code {
            MouseEventCodes::LeftButtonDown
            | MouseEventCodes::RightButtonDown
            | MouseEventCodes::MiddleButtonDown => {
                // The held-input registry note goes out BEFORE a
                // button-down injection: a backend panic after the
                // button physically went down but before the note
                // would leave it held and untracked (the stop
                // cleanup could not release what it never saw),
                // while a phantom entry for a button that never
                // went down only costs a harmless extra button-up
                // from that cleanup. It is repeated AFTER the
                // injection too: a stop landing between the first
                // note and the injection drains the registry and
                // releases before the button physically goes down,
                // so without the second note the down lands past
                // the cleanup untracked and stays stuck (the
                // registry dedups, so the repeat is free normally).
                ctx.playback
                    .note_injected_mouse_button(self.mouse_event_code);
                ctx.host.send_mouse_button(self.mouse_event_code, 0);
                ctx.playback
                    .note_injected_mouse_button(self.mouse_event_code);
            }
            MouseEventCodes::LeftButtonUp
            | MouseEventCodes::RightButtonUp
            | MouseEventCodes::MiddleButtonUp => {
                // Opposite order for a release, so a panicking
                // button-up stays registered and the stop cleanup
                // retries it. A checked failure (the backend
                // knows the event never landed) keeps the entry
                // the same way — noting the up would drop it
                // while the button is still physically held.
                if ctx.host.send_mouse_button_checked(self.mouse_event_code, 0) {
                    ctx.playback
                        .note_injected_mouse_button(self.mouse_event_code);
                }
            }
            MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel => {
                // `wheelDelta * 120` is unchecked — wrap like it does
                // (release mode wraps; keep debug builds panic-free too).
                // HorizontalWheel is recorded and offered in the edit
                // dialog, and every backend can inject it, so playback
                // sends it on the horizontal axis instead of dropping it.
                ctx.host.send_mouse_button(
                    self.mouse_event_code,
                    self.wheel_delta.wrapping_mul(WHEEL_DELTA),
                );
            }
            MouseEventCodes::Click | MouseEventCodes::RightClick => {
                let swapped = ctx.host.mouse_buttons_swapped();
                let (down, up) = match (self.mouse_event_code, swapped) {
                    (MouseEventCodes::Click, false) | (MouseEventCodes::RightClick, true) => (
                        MouseEventCodes::LeftButtonDown,
                        MouseEventCodes::LeftButtonUp,
                    ),
                    _ => (
                        MouseEventCodes::RightButtonDown,
                        MouseEventCodes::RightButtonUp,
                    ),
                };
                ctx.playback.note_injected_mouse_button(down);
                // A panic anywhere in the click (backend fault on
                // the down, or on the up itself) must not leave the
                // button held while playback continues with the
                // next command — that turns every later move into
                // a drag: attempt the release once, contained,
                // then let the panic surface as the command error.
                // If the release faults too, the down stays
                // registered so the stop cleanup retries it.
                // The down is re-noted right after it lands, for
                // the stop-between-note-and-injection race (see
                // the bare button-down arm above).
                let host = ctx.host;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    host.send_mouse_button(down, 0);
                }));
                if result.is_ok() {
                    ctx.playback.note_injected_mouse_button(down);
                }
                let result = result.and_then(|()| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // `PauseExecution(80)` — form-less overload, no
                        // stop check.
                        pause_execution(80, 0, None);
                        host.send_mouse_button_checked(up, 0)
                    }))
                });
                match result {
                    // A checked failure keeps the down registered
                    // for the stop cleanup, like a faulting up.
                    Ok(true) => ctx.playback.note_injected_mouse_button(up),
                    Ok(false) => {}
                    Err(payload) => {
                        let released =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                host.send_mouse_button_checked(up, 0)
                            }));
                        if matches!(released, Ok(true)) {
                            ctx.playback.note_injected_mouse_button(up);
                        }
                        std::panic::resume_unwind(payload);
                    }
                }
            }
            // Move only positions the cursor.
            _ => {}
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "MOUSE"
    }

    fn describe(&self) -> Vec<String> {
        let event = self.mouse_event_code.name();
        if matches!(
            self.mouse_event_code,
            MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel
        ) {
            return vec![
                "MOUSE".to_string(),
                event.to_string(),
                format!("{event}: {}", self.wheel_delta),
                String::new(),
            ];
        }
        let (c2, c3) = match self.coordinates_mode {
            CoordinatesMode::RelativeToForegroundWnd => (
                format!("Rel X = {}", self.mouse_x),
                format!("Rel Y = {}", self.mouse_y),
            ),
            CoordinatesMode::RelativeToCurrentMousePosition => (
                format!("Offset X = {}", self.mouse_x),
                format!("Offset Y = {}", self.mouse_y),
            ),
            CoordinatesMode::Absolute => (
                format!("X = {}", self.mouse_x),
                format!("Y = {}", self.mouse_y),
            ),
        };
        vec!["MOUSE".to_string(), event.to_string(), c2, c3]
    }

    fn item_color(&self) -> ItemColor {
        ItemColor::Green
    }

    fn to_line(&self) -> String {
        let (px, py) = match self.coordinates_mode {
            CoordinatesMode::RelativeToForegroundWnd => ("R", "R"),
            CoordinatesMode::RelativeToCurrentMousePosition => ("C", "C"),
            CoordinatesMode::Absolute => ("", ""),
        };
        format!(
            "Mouse : {px}{x} : {py}{y} : {event} : {wheel} : {use_cur} : {rand}",
            x = self.mouse_x,
            y = self.mouse_y,
            event = self.mouse_event_code.name(),
            wheel = self.wheel_delta,
            use_cur = if self.use_current_position_ignore_xy {
                "1"
            } else {
                "0"
            },
            rand = self.randomize_coordinates_by,
        )
    }

    fn kind(&self) -> CommandKind {
        CommandKind::Mouse
    }

    fn mouse_event_code(&self) -> Option<MouseEventCodes> {
        Some(self.mouse_event_code)
    }

    fn shift_coordinates(&mut self, dx: i32, dy: i32) {
        // C# BulkEditCoordsViaPrompt skips RelativeToCurrentMousePosition.
        if self.coordinates_mode == CoordinatesMode::RelativeToCurrentMousePosition {
            return;
        }
        self.mouse_x = self.mouse_x.wrapping_add(dx);
        self.mouse_y = self.mouse_y.wrapping_add(dy);
    }

    // ---- EditMouseForm dialog accessors (batch 1) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Mouse(
            crate::command::MouseDialogFields {
                mouse_x: self.mouse_x,
                mouse_y: self.mouse_y,
                mouse_event_code: self.mouse_event_code,
                wheel_delta: self.wheel_delta,
                use_current_position_ignore_xy: self.use_current_position_ignore_xy,
                coordinates_mode: self.coordinates_mode,
                randomize_coordinates_by: self.randomize_coordinates_by,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Mouse(f) = fields {
            self.mouse_x = f.mouse_x;
            self.mouse_y = f.mouse_y;
            self.mouse_event_code = f.mouse_event_code;
            self.wheel_delta = f.wheel_delta;
            self.use_current_position_ignore_xy = f.use_current_position_ignore_xy;
            self.coordinates_mode = f.coordinates_mode;
            self.randomize_coordinates_by = f.randomize_coordinates_by;
        }
    }
}

// ---------- KEYBOARD (KeyboardCommand) ----------

/// Port of `KeyboardCommand` — `'Keyboard : KeyName : KeyEvent'`, blue row.
/// `key_code` is a Windows VK code; names round-trip through
/// `key_name_by_vk`/`vk_by_key_name` (including the `KeyCode<n>` escape).
pub struct KeyboardCommand {
    pub key_code: i32,
    pub key_event_type: KeyboardEventType,
}

impl Default for KeyboardCommand {
    fn default() -> Self {
        Self {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyPress,
        }
    }
}

impl MacroCommand for KeyboardCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Port of `KeyboardCommand.SendKeys`: `keyCode == 160 || 16` is
        // remapped to VK_RSHIFT (161) before use; KeyPress = down + 100ms +
        // up where the 100ms is the form-less `PauseExecution` (no stop
        // check).
        let vk = if self.key_code == 160 || self.key_code == 16 {
            161
        } else {
            self.key_code
        };
        // A stop that landed before this command was dispatched
        // must not still inject a fresh key-down (KeyDown, or
        // the down half of KeyPress), like MOUSE. A bare KeyUp
        // is exempt: it only releases a key pressed before the
        // stop, and skipping it could leave that key stuck if
        // the stop cleanup already drained the registry.
        if self.key_event_type != KeyboardEventType::KeyUp && ctx.playback.is_stopped() {
            return None;
        }
        // Key codes are byte values (0 is the stored unbound
        // "none"), but the loader accepts any integer in the
        // `KeyCode<n>` spelling. An out-of-range code handed to a
        // backend is silently wrong: some backends drop it
        // without a word, and one that narrows it to a byte/word
        // injects a different key entirely (65601 narrows to
        // 'A'). Skip the event — nothing is injected or noted as
        // held, so down/up pairing stays balanced — and warn
        // once per distinct code. A stop that already landed
        // suppresses the warning: the user aborted, so the
        // skipped release needs no dialog.
        if !(0..=255).contains(&vk) {
            if !ctx.playback.is_stopped() {
                ctx.host.queue_backend_warning(
                    &format!("keyboard-key-out-of-range:{vk}"),
                    format!(
                        "KEYBOARD key code {vk} is outside the valid \
                         range 0-255, so the key event was skipped"
                    ),
                );
            }
            return None;
        }
        // The held-input registry note goes out BEFORE a KeyDown
        // injection: a backend panic after the key physically went
        // down but before the note would leave it held and untracked
        // (the stop cleanup could not release what it never saw),
        // while a phantom entry for a key that never went down only
        // costs a harmless extra KeyUp from that cleanup. It is
        // repeated AFTER the injection too: a stop landing between
        // the first note and the injection drains the registry and
        // releases before the key physically goes down, so without
        // the second note the down lands past the cleanup untracked
        // and stays stuck (the registry dedups, so the repeat is
        // free normally). KeyUp keeps the opposite order so a
        // panicking release stays registered and the cleanup
        // retries it.
        match self.key_event_type {
            KeyboardEventType::KeyDown => {
                ctx.playback
                    .note_injected_key(vk, KeyboardEventType::KeyDown);
                ctx.host.send_key(vk, KeyboardEventType::KeyDown);
                ctx.playback
                    .note_injected_key(vk, KeyboardEventType::KeyDown);
            }
            KeyboardEventType::KeyUp => {
                // Note only a release that landed: a checked
                // failure keeps the registry entry so the stop
                // cleanup retries it, like a panicking KeyUp.
                if ctx.host.send_key_checked(vk, KeyboardEventType::KeyUp) {
                    ctx.playback.note_injected_key(vk, KeyboardEventType::KeyUp);
                }
            }
            KeyboardEventType::KeyPress => {
                ctx.playback
                    .note_injected_key(vk, KeyboardEventType::KeyDown);
                // A panic anywhere in the press (backend fault on
                // the down, or on the up itself) must not leave the
                // key held while playback continues with the next
                // command: attempt the release once, contained,
                // then let the panic surface as the command error.
                // The down is re-noted right after it lands, for
                // the stop-between-note-and-injection race (see
                // the bare KeyDown arm above).
                let host = ctx.host;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    host.send_key(vk, KeyboardEventType::KeyDown);
                }));
                if result.is_ok() {
                    ctx.playback
                        .note_injected_key(vk, KeyboardEventType::KeyDown);
                }
                let result = result.and_then(|()| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        pause_execution(100, 0, None);
                        host.send_key_checked(vk, KeyboardEventType::KeyUp)
                    }))
                });
                match result {
                    // A checked failure keeps the down registered
                    // for the stop cleanup, like a faulting up.
                    Ok(true) => ctx.playback.note_injected_key(vk, KeyboardEventType::KeyUp),
                    Ok(false) => {}
                    Err(payload) => {
                        let released =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                host.send_key_checked(vk, KeyboardEventType::KeyUp)
                            }));
                        if matches!(released, Ok(true)) {
                            ctx.playback.note_injected_key(vk, KeyboardEventType::KeyUp);
                        }
                        std::panic::resume_unwind(payload);
                    }
                }
            }
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "KEYBOARD"
    }

    fn describe(&self) -> Vec<String> {
        vec![
            "KEYBOARD".to_string(),
            self.key_event_type.name().to_string(),
            format!("\"{}\"", key_name_by_vk(self.key_code)),
            String::new(),
        ]
    }

    fn item_color(&self) -> ItemColor {
        ItemColor::Blue
    }

    fn to_line(&self) -> String {
        format!(
            "Keyboard : {} : {}",
            key_name_by_vk(self.key_code),
            self.key_event_type.name()
        )
    }

    fn kind(&self) -> CommandKind {
        CommandKind::Keyboard
    }

    fn keyboard_key_info(&self) -> Option<(i32, KeyboardEventType)> {
        Some((self.key_code, self.key_event_type))
    }

    // ---- EditKeyboardForm dialog accessors (batch 1) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Keyboard(
            crate::command::KeyboardDialogFields {
                key_code: self.key_code,
                key_event_type: self.key_event_type,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Keyboard(f) = fields {
            self.key_code = f.key_code;
            self.key_event_type = f.key_event_type;
        }
    }
}

// ---------- clipboard / text commands ----------

/// Port of `TypeTextCommand` — `'TYPE TEXT : <escaped>'`, red row.
pub struct TypeTextCommand {
    pub text: String,
}

impl MacroCommand for TypeTextCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // C# checks `string.IsNullOrEmpty(Text)` — the field, not the
        // clipboard payload (TYPE ENVIRONMENT pastes even an empty value).
        if self.text.is_empty() {
            return None;
        }
        // C# evaluates `Text` as the `SetClipboardValue` argument — after
        // the snapshot/300ms/clear dance, not at command entry.
        type_text_via_clipboard(|| self.text.clone(), ctx.host, ctx.playback);
        None
    }

    fn command_name(&self) -> &'static str {
        "TYPE TEXT"
    }

    fn describe(&self) -> Vec<String> {
        vec!["TYPE TEXT".to_string(), self.text.clone()]
    }

    fn to_line(&self) -> String {
        format!("TYPE TEXT : {}", escape_text_last_field(&self.text))
    }

    // ---- EditTypeTextForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::PlainText(
            crate::command::PlainTextDialogFields {
                text: self.text.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::PlainText(f) = fields {
            self.text = f.text.clone();
        }
    }
}

/// Port of `TypeDateCommand` — `'TYPE DATE : <format>'`, red row.
/// Default format is the specified `"MM/dd/yyyy hh:mm:ss"`.
pub struct TypeDateCommand {
    pub format_string: String,
}

impl Default for TypeDateCommand {
    fn default() -> Self {
        Self {
            format_string: "MM/dd/yyyy hh:mm:ss".to_string(),
        }
    }
}

impl MacroCommand for TypeDateCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        if self.format_string.is_empty() {
            return None;
        }
        // `DateTime.Now.ToString(FormatString)` is the
        // `SetClipboardValue` argument — evaluated AFTER snapshot+300ms+
        // clear inside the clipboard dance, so the clock read happens
        // ~400ms into the command. Passing it lazily also preserves the
        // error state: a FormatException panics post-clear leaving the
        // clipboard cleared with no restore.
        type_text_via_clipboard(
            || format_local_now(&self.format_string),
            ctx.host,
            ctx.playback,
        );
        None
    }

    fn command_name(&self) -> &'static str {
        "TYPE DATE"
    }

    fn describe(&self) -> Vec<String> {
        vec!["TYPE DATE".to_string(), self.format_string.clone()]
    }

    fn to_line(&self) -> String {
        format!("TYPE DATE : {}", raw_last_field(&self.format_string))
    }

    // ---- EditTypeDateForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::PlainText(
            crate::command::PlainTextDialogFields {
                text: self.format_string.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::PlainText(f) = fields {
            self.format_string = f.text.clone();
        }
    }
}

/// Port of `TypeEnvirVar` — `'TYPE ENVIRONMENT : <name>'`, red row.
pub struct TypeEnvironmentCommand {
    pub var_name: String,
}

impl MacroCommand for TypeEnvironmentCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        if self.var_name.is_empty() {
            return None;
        }
        // The compiled runner treats the env var's VALUE as a
        // date-format string, while the app path pastes the raw
        // value; `compiled_runner` selects between them. An
        // undefined variable and a defined-but-empty one both type
        // nothing in either mode: feeding the empty string to the
        // date formatter would type the current date/time, which
        // neither an absent nor an empty variable asks for (the
        // TYPE DATE empty-format guard makes the same call).
        // Invalid specifiers in a non-empty runner value still
        // fail through the same path as TYPE DATE.
        // .NET returns the raw environment string; `var_os` + lossy
        // keeps non-UTF8 values instead of collapsing them to "".
        // `var_os` panics on a key containing '=' or NUL — .NET
        // `GetEnvironmentVariable` performs no such validation and just
        // returns null, so those names must read as unset here.
        let value = if self.var_name.is_empty()
            || self.var_name.contains('=')
            || self.var_name.contains('\0')
        {
            None
        } else {
            std::env::var_os(&self.var_name).map(|v| v.to_string_lossy().into_owned())
        };
        // An undefined variable (a typo, the `%NAME%` spelling
        // typed expecting expansion, a macro authored on a
        // machine where the variable exists) types nothing in
        // either mode, with no clue why. Surface it once per
        // name, like the INCREMENT/REPEAT clipboard skips; a
        // defined variable (empty included) re-arms the warning
        // and is itself authored behaviour, so it stays silent.
        match &value {
            Some(_) => ctx
                .host
                .forget_backend_warning_key(crate::clipboard::WARN_TYPE_ENV_UNDEFINED),
            None if !ctx.playback.is_stopped() => {
                ctx.host.queue_backend_warning(
                    crate::clipboard::WARN_TYPE_ENV_UNDEFINED,
                    format!(
                        "TYPE ENVIRONMENT typed nothing: the environment \
                         variable '{}' is not defined",
                        self.var_name
                    ),
                );
            }
            None => {}
        }
        let value = value.unwrap_or_default();
        // The env var read stays ahead of the dance. Only the
        // compiled-runner date formatting is lazy: it is evaluated
        // after snapshot+300ms+clear inside
        // `type_text_via_clipboard`, and only for a non-empty
        // value — undefined and defined-but-empty both paste the
        // empty string instead of the current date/time.
        let compiled = ctx.compiled_runner;
        type_text_via_clipboard(
            move || {
                if compiled && !value.is_empty() {
                    format_local_now(&value)
                } else {
                    value
                }
            },
            ctx.host,
            ctx.playback,
        );
        None
    }

    fn command_name(&self) -> &'static str {
        "TYPE ENVIRONMENT"
    }

    fn describe(&self) -> Vec<String> {
        vec!["TYPE ENVIRONMENT".to_string(), self.var_name.clone()]
    }

    fn to_line(&self) -> String {
        format!("TYPE ENVIRONMENT : {}", raw_last_field(&self.var_name))
    }

    // ---- EditTypeEnvirForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::PlainText(
            crate::command::PlainTextDialogFields {
                text: self.var_name.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::PlainText(f) = fields {
            self.var_name = f.text.clone();
        }
    }
}

/// A value entered at the multiline playback prompt, with CRLF
/// line endings. The prompt editors return LF for typed/pasted
/// lines and may keep a lone CR from a CR-only paste, while the
/// explicit SET CLIPBOARD text is stored with CRLF (the edit
/// dialog's multiline normalization and the `.mcr` `{#crlf#}`
/// unescape) and a multiline text box returns CRLF — without
/// this, the same two lines landed on the clipboard with
/// different bytes depending on which entry path produced them,
/// and a paste target received LF/CR-only text the explicit
/// form would never have written.
fn prompted_clipboard_text(text: String) -> String {
    if !text.contains(['\r', '\n']) {
        return text;
    }
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

/// Port of `SetClipboardCommand` —
/// `'SET CLIPBOARD : <text> : <promptFlag> : <promptText>'`, red row.
/// Quirk preserved: `ToString` escapes newlines but NOT `" : "` in the text,
/// unlike TYPE TEXT.
pub struct SetClipboardCommand {
    text: String,
    prompt_for_value: bool,
    pub prompt_text: String,
}

impl SetClipboardCommand {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            prompt_for_value: false,
            prompt_text: "Please enter the text to store in clipboard:".to_string(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
    }

    pub fn prompt_for_value(&self) -> bool {
        self.prompt_for_value
    }

    /// `PromptForValue` setter quirk: enabling it clears `Text`.
    pub fn set_prompt_for_value(&mut self, value: bool) {
        self.prompt_for_value = value;
        if value {
            self.text.clear();
        }
    }

    /// The text as stored/shown outside playback. Playback writes
    /// the prompted value into `text` (the specified assignment),
    /// but that value was entered for this run only: the loader's
    /// `PromptForValue` setter clears it on reload, so serialising
    /// it would persist a run-time entry (often a credential the
    /// prompt exists to keep out of the macro) for no functional
    /// gain, and showing it would leave it in the command list and
    /// the edit dialog after playback. Mask it everywhere except
    /// the in-memory `text()` itself.
    fn stored_text(&self) -> &str {
        if self.prompt_for_value {
            ""
        } else {
            &self.text
        }
    }
}

impl MacroCommand for SetClipboardCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // A stop that landed before this command was dispatched
        // must not still pop the prompt dialog.
        if ctx.playback.is_stopped() {
            return None;
        }
        if self.prompt_for_value {
            self.text = prompted_clipboard_text(ctx.playback.prompt_string(&self.prompt_text, true));
        }
        let written = set_clipboard_value_stoppable(&self.text, ctx.host, Some(&*ctx.playback));
        if !written && !ctx.playback.is_stopped() {
            // Contention gate gave up or every write retry failed:
            // the clipboard keeps its old contents. Silent, the
            // next PASTE pastes stale text with no clue why —
            // surface it once (without the text), like INCREMENT
            // CLIPBOARD does.
            ctx.host.queue_backend_warning(
                crate::clipboard::WARN_SET_WRITE_FAILED,
                "SET CLIPBOARD could not update the clipboard, so its \
                 previous contents are still in place"
                    .to_string(),
            );
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "SET CLIPBOARD"
    }

    fn describe(&self) -> Vec<String> {
        vec!["SET CLIPBOARD".to_string(), self.stored_text().to_string()]
    }

    fn to_line(&self) -> String {
        // Full escape_text chain like TYPE TEXT: the parser applies
        // the matching unescape, so emitting " : " raw re-split the
        // fields on reload and shifted flag/prompt into the text.
        // A prompted value is never serialised (see `stored_text`).
        let standard = escape_text(self.stored_text());
        // Text ending in " :" with the default prompt tail:
        // sacrificial form, or the canonical tail re-splits it.
        if !self.prompt_for_value
            && self.prompt_text == "Please enter the text to store in clipboard:"
            && middle_field_needs_sacrificial_tail(&standard)
            && crate::command::unescape_text(&standard) == self.stored_text()
        {
            return format!("SET CLIPBOARD : {standard} :");
        }
        let flag = if self.prompt_for_value { "1" } else { "0" };
        let prompt = raw_last_field(&self.prompt_text);
        let line = |text: &str| format!("SET CLIPBOARD : {text} : {flag} : {prompt}");
        // Overlapping separators ("a : : 1") survive the plain
        // chain as a raw " : " that re-splits on reload and
        // shifts flag/prompt; pick an encoding of the same text
        // that parses back to these exact fields.
        let expected = crate::command::SetClipboardDialogFields {
            text: self.stored_text().to_string(),
            prompt_for_value: self.prompt_for_value,
            prompt_text: self.prompt_text.clone(),
        };
        let text = escape_text_middle_field(self.stored_text(), |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0].lock().unwrap_or_else(|e| e.into_inner()).edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::SetClipboard(f)) if f == expected
                    )
            })
        });
        line(&text)
    }

    // ---- EditSetClipForm dialog accessors (batch 2) ----
    //
    // Apply order mirrors the specified `SaveCommand`: Text first, then the
    // `PromptForValue` setter (which clears `Text` when enabling — the
    // preserved quirk), then `PromptText`.

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::SetClipboard(
            crate::command::SetClipboardDialogFields {
                // Masked like `to_line`: the edit dialog must not
                // prefill (or, on switching to the explicit radio,
                // store) the value entered at the last prompt.
                text: self.stored_text().to_string(),
                prompt_for_value: self.prompt_for_value(),
                prompt_text: self.prompt_text.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::SetClipboard(f) = fields {
            self.set_text(f.text.clone());
            self.set_prompt_for_value(f.prompt_for_value);
            self.prompt_text = f.prompt_text.clone();
        }
    }
}

/// Port of `IncrementClpbrdCommand` — `'INCREMENT CLIPBOARD : <value>'`,
/// red row. Writes back only when the clipboard parses as an int.
pub struct IncrementClipboardCommand {
    pub value: i32,
}

impl MacroCommand for IncrementClipboardCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Shared port parses i32-range-checked (`int.TryParse`); `Value` stays i32 like
        // the specified behaviour `int.Parse` on load.
        increment_clipboard_stoppable(self.value, ctx.host, Some(&*ctx.playback));
        None
    }

    fn command_name(&self) -> &'static str {
        "INCREMENT CLIPBOARD"
    }

    fn describe(&self) -> Vec<String> {
        vec!["INCREMENT CLIPBOARD".to_string(), self.value.to_string()]
    }

    fn to_line(&self) -> String {
        format!("INCREMENT CLIPBOARD : {}", self.value)
    }

    // ---- EditIncrClipForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IncrementClipboard(
            crate::command::IncrementClipboardDialogFields { value: self.value },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IncrementClipboard(f) = fields {
            self.value = f.value;
        }
    }
}

/// Port of `PasteCommand` — `'PASTE'`, red row.
pub struct PasteCommand;

impl MacroCommand for PasteCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        paste(ctx.host, ctx.playback);
        None
    }

    fn command_name(&self) -> &'static str {
        "PASTE"
    }

    fn to_line(&self) -> String {
        "PASTE".to_string()
    }
}

/// Port of `ClearClipboardCommand` — `'CLEAR CLIPBOARD'`, red row.
pub struct ClearClipboardCommand;

impl MacroCommand for ClearClipboardCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Like the sibling clipboard commands (SET/INCREMENT/
        // PASTE/TYPE TEXT all check), a stop that landed before
        // dispatch must not still destroy the user's clipboard.
        if ctx.playback.is_stopped() {
            return None;
        }
        if !empty_clipboard(ctx.host) && !ctx.playback.is_stopped() {
            // The clear never landed: the clipboard keeps its old
            // contents. Silent, the next PASTE pastes stale text
            // with no clue why — surface it once, like SET
            // CLIPBOARD does.
            ctx.host.queue_backend_warning(
                crate::clipboard::WARN_CLEAR_FAILED,
                "CLEAR CLIPBOARD could not clear the clipboard, so its \
                 previous contents are still in place"
                    .to_string(),
            );
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "CLEAR CLIPBOARD"
    }

    fn to_line(&self) -> String {
        "CLEAR CLIPBOARD".to_string()
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{PlatformHost, PlaybackHost, WarningClaim, WarningGate};
    use crate::primitives::{vk_by_key_name, Rect};
    use crate::settings::Settings;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Records every host call as `kind:detail` strings.
    struct MockHost {
        events: Mutex<Vec<String>>,
        cursor: Mutex<Option<(i32, i32)>>,
        fg_rect: Option<Rect>,
        swapped: bool,
        clipboard: Mutex<Option<String>>,
        /// When set, `send_key` KeyDown panics after logging — a
        /// backend fault with the key already physically down.
        panic_on_key_down: AtomicBool,
        /// When set, `send_mouse_button` panics after logging a
        /// button-down / button-up — a backend fault with the button
        /// already physically down / the release unconfirmed.
        panic_on_mouse_down: AtomicBool,
        panic_on_mouse_up: AtomicBool,
        /// `(key, message)` pairs from `queue_backend_warning`,
        /// after the same dedup gate the real backends apply.
        warnings: Mutex<Vec<(String, String)>>,
        warning_gate: Mutex<WarningGate>,
        /// When set, `clipboard_try_clear` fails and leaves the
        /// clipboard contents in place.
        clipboard_clear_fails: AtomicBool,
        /// `clipboard_wait_for_free` result — `false` models a
        /// clipboard that stays contended past the gate, so the
        /// SET CLIPBOARD write is never issued.
        clipboard_gate_free: AtomicBool,
        /// When set, a cursor/foreground-rect query flips this
        /// stop flag before answering — an abort landing while
        /// the query is in flight.
        stop_on_query: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, `set_cursor_pos` flips this stop flag after
        /// logging — an abort landing while the move injection
        /// is in flight.
        stop_on_cursor_set: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, `send_key` KeyDown flips this stop flag after
        /// logging — an abort landing while the injection is in
        /// flight, before the matching release.
        stop_on_key_down: Mutex<Option<Arc<AtomicBool>>>,
    }

    impl PlatformHost for MockHost {
        fn set_cursor_pos(&self, x: i32, y: i32) {
            self.events.lock().unwrap().push(format!("cursor:{x},{y}"));
            *self.cursor.lock().unwrap() = Some((x, y));
            if let Some(flag) = self.stop_on_cursor_set.lock().unwrap().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        fn get_cursor_pos(&self) -> Option<(i32, i32)> {
            if let Some(flag) = self.stop_on_query.lock().unwrap().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
            *self.cursor.lock().unwrap()
        }
        fn send_mouse_button(&self, code: MouseEventCodes, delta: i32) {
            self.events
                .lock()
                .unwrap()
                .push(format!("mouse:{}:{delta}", code.name()));
            let is_down = matches!(
                code,
                MouseEventCodes::LeftButtonDown
                    | MouseEventCodes::RightButtonDown
                    | MouseEventCodes::MiddleButtonDown
            );
            let is_up = matches!(
                code,
                MouseEventCodes::LeftButtonUp
                    | MouseEventCodes::RightButtonUp
                    | MouseEventCodes::MiddleButtonUp
            );
            if (is_down && self.panic_on_mouse_down.load(Ordering::Relaxed))
                || (is_up && self.panic_on_mouse_up.load(Ordering::Relaxed))
            {
                panic!("backend fault on mouse button");
            }
        }
        fn mouse_buttons_swapped(&self) -> bool {
            self.swapped
        }
        fn send_key(&self, vk: i32, event: KeyboardEventType) {
            self.events
                .lock()
                .unwrap()
                .push(format!("key:{vk}:{:?}", event));
            if event == KeyboardEventType::KeyDown {
                if let Some(flag) = self.stop_on_key_down.lock().unwrap().as_ref() {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            if event == KeyboardEventType::KeyDown && self.panic_on_key_down.load(Ordering::Relaxed)
            {
                panic!("backend fault on key down");
            }
        }
        fn send_keybd_event(&self, vk: i32, event: KeyboardEventType) {
            // Distinct tag so tests can prove SendControlV routes through
            // the keybd_event port, not the generic send_key path.
            self.events
                .lock()
                .unwrap()
                .push(format!("keybd:{vk}:{:?}", event));
        }
        fn clipboard_get_text(&self) -> Option<String> {
            // &self — reads aren't logged; writers are.
            self.clipboard.lock().unwrap().clone()
        }
        fn clipboard_set_text(&self, text: &str) {
            self.events.lock().unwrap().push(format!("clip:set:{text}"));
            *self.clipboard.lock().unwrap() = Some(text.to_string());
        }
        fn clipboard_clear(&self) {
            self.events.lock().unwrap().push("clip:clear".to_string());
            *self.clipboard.lock().unwrap() = None;
        }
        fn clipboard_try_clear(&self) -> bool {
            self.events.lock().unwrap().push("clip:clear".to_string());
            if self.clipboard_clear_fails.load(Ordering::Relaxed) {
                return false;
            }
            *self.clipboard.lock().unwrap() = None;
            true
        }
        fn clipboard_wait_for_free(&self) -> bool {
            self.clipboard_gate_free.load(Ordering::Relaxed)
        }
        fn get_foreground_window_rect(&self) -> Option<Rect> {
            if let Some(flag) = self.stop_on_query.lock().unwrap().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
            self.fg_rect
        }
        fn queue_backend_warning(&self, key: &str, msg: String) {
            // Mirror the real backends: dedup by kind+subject, so
            // a repeated failure warns once.
            let claim = self
                .warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .claim(key, &msg);
            if matches!(claim, WarningClaim::Show { .. }) {
                self.warnings.lock().unwrap().push((key.to_string(), msg));
            }
        }
        fn forget_backend_warning_key(&self, key: &str) {
            self.warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget_key(key);
        }
    }

    struct MockPlayback {
        stopped: Arc<AtomicBool>,
        /// Thread-flippable pause flag for the DELAY freeze test (the
        /// command runs on the test thread, so a helper thread flips
        /// this mid-delay, like the engine pause hotkey would).
        paused: Arc<AtomicBool>,
        prompt: String,
        noted_keys: Vec<(i32, KeyboardEventType)>,
        noted_buttons: Vec<MouseEventCodes>,
    }
    impl PlaybackHost for MockPlayback {
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::Relaxed)
        }
        fn is_paused(&self) -> bool {
            self.paused.load(Ordering::SeqCst)
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {}
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
        fn prompt_string(&self, _text: &str, _multiline: bool) -> String {
            self.prompt.clone()
        }
        fn note_injected_key(&mut self, vk: i32, event: KeyboardEventType) {
            self.noted_keys.push((vk, event));
        }
        fn note_injected_mouse_button(&mut self, code: MouseEventCodes) {
            self.noted_buttons.push(code);
        }
    }

    /// RAII env-var guard: `set` records the prior value and `Drop`
    /// restores it (or removes the var), so a failed assert can't leak
    /// `set_var` state into the rest of the test binary.
    struct EnvVar(&'static str, Option<String>);

    impl EnvVar {
        fn set(name: &'static str, value: &str) -> Self {
            let prev = std::env::var(name).ok();
            std::env::set_var(name, value);
            EnvVar(name, prev)
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            match &self.1 {
                Some(v) => std::env::set_var(self.0, v),
                None => std::env::remove_var(self.0),
            }
        }
    }

    fn mock_host() -> MockHost {
        MockHost {
            events: Mutex::new(Vec::new()),
            cursor: Mutex::new(None),
            fg_rect: None,
            swapped: false,
            clipboard: Mutex::new(None),
            panic_on_key_down: AtomicBool::new(false),
            panic_on_mouse_down: AtomicBool::new(false),
            panic_on_mouse_up: AtomicBool::new(false),
            warnings: Mutex::new(Vec::new()),
            warning_gate: Mutex::new(WarningGate::default()),
            clipboard_clear_fails: AtomicBool::new(false),
            clipboard_gate_free: AtomicBool::new(true),
            stop_on_query: Mutex::new(None),
            stop_on_cursor_set: Mutex::new(None),
            stop_on_key_down: Mutex::new(None),
        }
    }

    fn mock_playback() -> MockPlayback {
        MockPlayback {
            stopped: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            prompt: "entered".to_string(),
            noted_keys: Vec::new(),
            noted_buttons: Vec::new(),
        }
    }

    fn shared(cmd: impl MacroCommand + 'static) -> crate::command::SharedCommand {
        Arc::new(Mutex::new(cmd))
    }

    fn run(
        cmd: &mut dyn MacroCommand,
        index: usize,
        commands: &[crate::command::SharedCommand],
        host: &MockHost,
        playback: &mut MockPlayback,
        settings: &Settings,
    ) -> Option<usize> {
        run_mode(cmd, index, commands, host, playback, settings, false)
    }

    fn run_mode(
        cmd: &mut dyn MacroCommand,
        index: usize,
        commands: &[crate::command::SharedCommand],
        host: &MockHost,
        playback: &mut MockPlayback,
        settings: &Settings,
        compiled_runner: bool,
    ) -> Option<usize> {
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let (own_kind, own_mouse_event_code) = crate::command::probe(commands, index);
        let mut cx = CommandContext {
            index,
            commands,
            label_commands: &labels,
            repeaters: &mut repeaters,
            host,
            playback,
            settings,
            own_kind,
            own_mouse_event_code,
            compiled_runner,
            structure: None,
        };
        cmd.process(&mut cx)
    }

    // ---------- to_line golden strings (C# ToString) ----------

    #[test]
    fn delay_to_line() {
        let d = DelayCommand {
            pause_in_milliseconds: 500,
            randomize: false,
            randomize_milliseconds: 0,
        };
        assert_eq!(d.to_line(), "DELAY : 500");
        let d = DelayCommand {
            pause_in_milliseconds: 500,
            randomize: true,
            randomize_milliseconds: 100,
        };
        assert_eq!(d.to_line(), "DELAY : 500 : 1 : 100");
        assert_eq!(d.command_name(), "DELAY");
        assert_eq!(d.item_color(), ItemColor::Gray);
        assert_eq!(d.describe(), vec!["DELAY".to_string(), "500".to_string()]);
    }

    #[test]
    fn mouse_to_line_modes() {
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: -20,
            ..Default::default()
        };
        m.mouse_event_code = MouseEventCodes::Click;
        assert_eq!(m.to_line(), "Mouse : 10 : -20 : Click : 0 : 0 : 0");
        m.coordinates_mode = CoordinatesMode::RelativeToForegroundWnd;
        assert_eq!(m.to_line(), "Mouse : R10 : R-20 : Click : 0 : 0 : 0");
        m.coordinates_mode = CoordinatesMode::RelativeToCurrentMousePosition;
        assert_eq!(m.to_line(), "Mouse : C10 : C-20 : Click : 0 : 0 : 0");
        m.use_current_position_ignore_xy = true;
        m.randomize_coordinates_by = 5;
        m.mouse_event_code = MouseEventCodes::Wheel;
        m.wheel_delta = 3;
        assert_eq!(m.to_line(), "Mouse : C10 : C-20 : Wheel : 3 : 1 : 5");
        assert_eq!(m.command_name(), "MOUSE");
        assert_eq!(m.item_color(), ItemColor::Green);
        assert_eq!(
            m.describe(),
            vec![
                "MOUSE".to_string(),
                "Wheel".to_string(),
                "Wheel: 3".to_string(),
                String::new(),
            ]
        );
        m.mouse_event_code = MouseEventCodes::Move;
        assert_eq!(
            m.describe(),
            vec![
                "MOUSE".to_string(),
                "Move".to_string(),
                "Offset X = 10".to_string(),
                "Offset Y = -20".to_string(),
            ]
        );
    }

    #[test]
    fn keyboard_to_line() {
        let k = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyPress,
        };
        assert_eq!(k.to_line(), "Keyboard : A : KeyPress");
        let k = KeyboardCommand {
            key_code: 8,
            key_event_type: KeyboardEventType::KeyDown,
        };
        assert_eq!(k.to_line(), "Keyboard : Back : KeyDown");
        let k = KeyboardCommand {
            key_code: 999,
            key_event_type: KeyboardEventType::KeyUp,
        };
        assert_eq!(k.to_line(), "Keyboard : KeyCode999 : KeyUp");
        // vk -> name -> vk round-trip incl. the KeyCode escape.
        assert_eq!(vk_by_key_name("KeyCode77"), 77);
        assert_eq!(k.command_name(), "KEYBOARD");
        assert_eq!(k.item_color(), ItemColor::Blue);
        assert_eq!(
            k.describe(),
            vec![
                "KEYBOARD".to_string(),
                "KeyUp".to_string(),
                "\"KeyCode999\"".to_string(),
                String::new(),
            ]
        );
        assert_eq!(k.kind(), CommandKind::Keyboard);
    }

    #[test]
    fn text_commands_to_line() {
        let t = TypeTextCommand {
            text: "a : b\nc\rd".to_string(),
        };
        // \n -> {#crlf#}, \r removed, " : " -> " :: ".
        assert_eq!(t.to_line(), "TYPE TEXT : a :: b{#crlf#}cd");
        assert_eq!(
            t.describe(),
            vec!["TYPE TEXT".to_string(), "a : b\nc\rd".to_string()]
        );

        let d = TypeDateCommand::default();
        assert_eq!(d.format_string, "MM/dd/yyyy hh:mm:ss");
        assert_eq!(d.to_line(), "TYPE DATE : MM/dd/yyyy hh:mm:ss");

        let e = TypeEnvironmentCommand {
            var_name: "PATH".to_string(),
        };
        assert_eq!(e.to_line(), "TYPE ENVIRONMENT : PATH");

        let i = IncrementClipboardCommand { value: 5 };
        assert_eq!(i.to_line(), "INCREMENT CLIPBOARD : 5");

        assert_eq!(PasteCommand.to_line(), "PASTE");
        assert_eq!(ClearClipboardCommand.to_line(), "CLEAR CLIPBOARD");
    }

    #[test]
    fn set_clipboard_to_line_quirk() {
        let mut s = SetClipboardCommand::new("hi : there\nnext");
        // Full escape chain: " : " -> " :: " so the parser's unescape
        // restores the text instead of re-splitting fields on reload.
        assert_eq!(
            s.to_line(),
            "SET CLIPBOARD : hi :: there{#crlf#}next : 0 : Please enter the text to store in clipboard:"
        );
        s.set_prompt_for_value(true);
        assert!(s.text().is_empty()); // setter quirk clears Text
        assert_eq!(
            s.to_line(),
            "SET CLIPBOARD :  : 1 : Please enter the text to store in clipboard:"
        );
    }

    // ---------- playback ----------

    #[test]
    fn delay_quirk_forces_full_ms_between_keyboards() {
        // playback_speed 0 -> coefficient 1.3^-5 < 1.
        let settings = Settings {
            playback_speed: 0,
            ..Default::default()
        };
        let commands: Vec<_> = vec![
            shared(KeyboardCommand::default()),
            shared(KeyboardCommand::default()),
            shared(KeyboardCommand::default()),
        ];
        let host = mock_host();
        let mut playback = mock_playback();
        let mut d = DelayCommand {
            pause_in_milliseconds: 29,
            randomize: false,
            randomize_milliseconds: 0,
        };

        let start = std::time::Instant::now();
        run(&mut d, 1, &commands, &host, &mut playback, &settings);
        // Quirk: coefficient forced to 1.0 -> ~29ms instead of ~8ms.
        assert!(start.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn delay_freezes_while_playback_paused() {
        // Pause only parks the worker at command boundaries, so a
        // DELAY whose deadline kept running while paused expired
        // behind the "Paused" status: resuming before the delay
        // ended made the pause a no-op (the next command fired at
        // the original time), and resuming after it fired the next
        // command immediately. Like the WAIT freeze, only unpaused
        // time must count toward the delay; stop still breaks it.
        let settings = Settings::default();
        let commands: Vec<_> = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let paused = Arc::clone(&playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            paused.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
            paused.store(false, Ordering::SeqCst);
        });
        let mut d = DelayCommand {
            pause_in_milliseconds: 400,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let start = std::time::Instant::now();
        run(&mut d, 0, &commands, &host, &mut playback, &settings);
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        // 400 ms of unpaused delay + ~600 ms paused; without the
        // freeze this returns at ~400 ms, long before resume.
        assert!(
            elapsed >= Duration::from_millis(800),
            "delay expired during pause: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");

        // Stop breaks the freeze: a paused hour-long delay returns
        // promptly once stopped (stop also clears the pause flag in
        // the engine; here the flag stays set to prove stop alone
        // is enough).
        let mut playback = mock_playback();
        playback.paused.store(true, Ordering::SeqCst);
        let stopped = Arc::clone(&playback.stopped);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopped.store(true, Ordering::SeqCst);
        });
        let mut d = DelayCommand {
            pause_in_milliseconds: 60_000,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let start = std::time::Instant::now();
        run(&mut d, 0, &commands, &host, &mut playback, &settings);
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(1500),
            "stop did not break the paused delay: {elapsed:?}"
        );
    }

    #[test]
    fn delay_pause_chunks_preserve_scaled_total() {
        // In-range and non-positive values pass through as one chunk.
        assert_eq!(delay_pause_chunks(500.0), vec![500]);
        assert_eq!(delay_pause_chunks(0.0), vec![0]);
        assert_eq!(delay_pause_chunks(-5.0), vec![-5]);
        assert_eq!(delay_pause_chunks(i32::MAX as f64), vec![i32::MAX]);
        // Scaled past i32 (coefficient > 1 on a near-max delay): chunks
        // sum to the scaled total instead of saturating at i32::MAX.
        let scaled = (i32::MAX as f64 * 1.3f64.powi(4)).round_ties_even();
        let chunks = delay_pause_chunks(scaled);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| *c > 0));
        assert_eq!(chunks.iter().map(|c| *c as i64).sum::<i64>(), scaled as i64);
        // A nonsensical scaled value cannot allocate an unbounded
        // chunk list: the total caps at the largest legitimate
        // scaling (under 3 chunks).
        let chunks = delay_pause_chunks(1e30);
        assert!(chunks.len() <= 3);
        assert_eq!(
            chunks.iter().map(|c| *c as i64).sum::<i64>(),
            i32::MAX as i64 * 3
        );
    }

    #[test]
    fn scaled_delay_ms_rounding_and_small_delays() {
        // Banker's rounding on exact halves.
        assert_eq!(scaled_delay_ms(5, 0.5), 2.0);
        assert_eq!(scaled_delay_ms(7, 0.5), 4.0);
        assert_eq!(scaled_delay_ms(25, 0.5), 12.0);
        // Normal speed is identity, including zero/negative payloads
        // (hand-edited files): they stay non-positive and the pause
        // is a no-op downstream.
        assert_eq!(scaled_delay_ms(1000, 1.0), 1000.0);
        assert_eq!(scaled_delay_ms(0, 2.8561), 0.0);
        assert_eq!(scaled_delay_ms(-100, 2.8561), -286.0);
        // Fastest speed (1.3^-5 ~= 0.269): delays up to 9ms scale to
        // the <=2ms no-op, 10ms is the first that still waits.
        let fastest = 1.3f64.powi(-5);
        assert_eq!(scaled_delay_ms(1, fastest), 0.0);
        assert_eq!(scaled_delay_ms(9, fastest), 2.0);
        assert_eq!(scaled_delay_ms(10, fastest), 3.0);
        // Slowest speed inflates, it does not shrink: 30ms -> 86ms.
        assert_eq!(scaled_delay_ms(30, 1.3f64.powi(4)), 86.0);
        // Ignore-timeouts coefficient zeroes any payload.
        assert_eq!(scaled_delay_ms(i32::MAX, 0.0), 0.0);
    }

    #[test]
    fn delay_pause_plan_keeps_randomize_past_i32() {
        // Single chunk: randomize rides on the base, unscaled.
        assert_eq!(delay_pause_plan(500.0, 250), vec![(500, 250)]);
        assert_eq!(delay_pause_plan(0.0, 250), vec![(0, 250)]);
        assert_eq!(delay_pause_plan(-5.0, 0), vec![(-5, 0)]);
        // A negative base (hand-edited file) still carries its
        // randomize add-on on the same pause: the draw is added to
        // the base downstream, not dropped with it.
        assert_eq!(delay_pause_plan(-5.0, 250), vec![(-5, 250)]);
        // Multi-chunk (scaled past i32::MAX): the first chunk is
        // i32::MAX, so a randomize riding there would saturate and
        // vanish; it trails as its own pause and the base total is
        // preserved exactly.
        let scaled = scaled_delay_ms(i32::MAX, 1.3f64.powi(4));
        let plan = delay_pause_plan(scaled, 60_000);
        assert_eq!(plan.last(), Some(&(0, 60_000)));
        assert!(plan[..plan.len() - 1].iter().all(|&(_, r)| r == 0));
        assert_eq!(
            plan.iter().map(|&(c, _)| c as i64).sum::<i64>(),
            scaled as i64
        );
        // No randomize: no trailing pause.
        let plan = delay_pause_plan(scaled, 0);
        assert!(plan.iter().all(|&(_, r)| r == 0));
        assert_eq!(
            plan.iter().map(|&(c, _)| c as i64).sum::<i64>(),
            scaled as i64
        );
        // Single chunk near i32::MAX: base + draw saturating inside
        // the pause would silently shorten the random component.
        // The draw is < randomize_ms, so a base whose largest
        // possible total is exactly i32::MAX still rides, and one
        // millisecond more splits into base + trailing random.
        assert_eq!(
            delay_pause_plan(f64::from(i32::MAX - 9), 10),
            vec![(i32::MAX - 9, 10)]
        );
        assert_eq!(
            delay_pause_plan(f64::from(i32::MAX - 8), 10),
            vec![(i32::MAX - 8, 0), (0, 10)]
        );
        assert_eq!(
            delay_pause_plan(f64::from(i32::MAX), i32::MAX),
            vec![(i32::MAX, 0), (0, i32::MAX)]
        );
        // A negative randomize errors before sleeping, so even a
        // multi-chunk plan carries it on the first chunk instead
        // of reporting it after the base delay.
        let plan = delay_pause_plan(scaled, -5);
        assert_eq!(plan[0].1, -5);
        assert!(plan[1..].iter().all(|&(_, r)| r == 0));
        assert_eq!(
            plan.iter().map(|&(c, _)| c as i64).sum::<i64>(),
            scaled as i64
        );
    }

    #[test]
    fn delay_quirk_applies_under_ignore_timeouts() {
        // Pin the current interaction: ignore-timeouts zeroes the
        // coefficient, which is < 1, so a short DELAY bracketed by
        // two keyboard commands still keeps its full duration
        // instead of vanishing. Unbracketed delays do vanish.
        let settings = Settings {
            playback_ignore_timeouts: true,
            ..Default::default()
        };
        let commands: Vec<_> = vec![
            shared(KeyboardCommand::default()),
            shared(KeyboardCommand::default()),
            shared(KeyboardCommand::default()),
        ];
        let host = mock_host();
        let mut playback = mock_playback();
        let mut d = DelayCommand {
            pause_in_milliseconds: 29,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let start = std::time::Instant::now();
        run(&mut d, 1, &commands, &host, &mut playback, &settings);
        assert!(start.elapsed() >= Duration::from_millis(25));

        let mut playback = mock_playback();
        let start = std::time::Instant::now();
        run(&mut d, 0, &commands, &host, &mut playback, &settings);
        assert!(start.elapsed() < Duration::from_millis(25));
    }

    #[test]
    fn delay_randomize_ignored_under_ignore_timeouts() {
        // "Ignore timeouts entirely" must collapse the whole DELAY,
        // not just its scaled base: the randomize add-on is part of
        // the same timeout, so a DELAY with a large random span
        // must not still wait out a random draw (up to the full
        // span) while the setting promises superfast playback.
        // (The <30ms bracketed quirk above is a separate pinned
        // interaction and is untouched.)
        let settings = Settings {
            playback_ignore_timeouts: true,
            ..Default::default()
        };
        let commands: Vec<_> = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let mut d = DelayCommand {
            pause_in_milliseconds: 0,
            randomize: true,
            randomize_milliseconds: 2_000,
        };
        let start = std::time::Instant::now();
        run(&mut d, 0, &commands, &host, &mut playback, &settings);
        assert!(
            start.elapsed() < Duration::from_millis(25),
            "randomize add-on waited under ignore-timeouts: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn delay_no_quirk_between_mixed_kinds() {
        let settings = Settings {
            playback_speed: 0,
            ..Default::default()
        };
        // Neighbours are keyboard + mouse: neither both-keyboard nor
        // both-mouse, so the coefficient stays < 1.
        let commands: Vec<_> = vec![
            shared(KeyboardCommand::default()),
            shared(MouseCommand::default()),
            shared(MouseCommand::default()),
        ];
        let host = mock_host();
        let mut playback = mock_playback();
        let mut d = DelayCommand {
            pause_in_milliseconds: 29,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let start = std::time::Instant::now();
        run(&mut d, 1, &commands, &host, &mut playback, &settings);
        // 29 * 0.2695 ~= 7.8ms — well under the 25ms quirk threshold.
        assert!(start.elapsed() < Duration::from_millis(25));
    }

    #[test]
    fn delay_no_quirk_when_neighbor_is_move() {
        let settings = Settings {
            playback_speed: 0,
            ..Default::default()
        };
        // Both neighbours are Mouse-kind but the next one is a Move — the
        // specified exempts only non-Move mouse pairs.
        let commands: Vec<_> = vec![
            shared(MouseCommand {
                mouse_event_code: MouseEventCodes::LeftButtonDown,
                ..Default::default()
            }),
            shared(MouseCommand::default()),
            shared(MouseCommand {
                mouse_event_code: MouseEventCodes::Move,
                ..Default::default()
            }),
        ];
        let host = mock_host();
        let mut playback = mock_playback();
        let mut d = DelayCommand {
            pause_in_milliseconds: 29,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let start = std::time::Instant::now();
        run(&mut d, 1, &commands, &host, &mut playback, &settings);
        assert!(start.elapsed() < Duration::from_millis(25));
    }

    #[test]
    fn delay_quirk_between_non_move_mice() {
        let settings = Settings {
            playback_speed: 0,
            ..Default::default()
        };
        let mouse = || {
            shared(MouseCommand {
                mouse_event_code: MouseEventCodes::LeftButtonDown,
                ..Default::default()
            })
        };
        let commands: Vec<_> = vec![mouse(), mouse(), mouse()];
        let host = mock_host();
        let mut playback = mock_playback();
        let mut d = DelayCommand {
            pause_in_milliseconds: 29,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let start = std::time::Instant::now();
        run(&mut d, 1, &commands, &host, &mut playback, &settings);
        assert!(start.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn mouse_move_event_only_positions() {
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = MouseCommand {
            mouse_x: 100,
            mouse_y: 200,
            mouse_event_code: MouseEventCodes::Move,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((100, 200)));
        assert_eq!(*host.events.lock().unwrap(), vec!["cursor:100,200"]);
    }

    #[test]
    fn mouse_click_is_down_pause_up() {
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = MouseCommand {
            mouse_x: 5,
            mouse_y: 6,
            ..Default::default()
        };
        let start = std::time::Instant::now();
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert!(start.elapsed() >= Duration::from_millis(75));
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![
                "cursor:5,6",
                "mouse:LeftButtonDown:0",
                "mouse:LeftButtonUp:0"
            ]
        );
    }

    #[test]
    fn mouse_click_panic_still_releases_button() {
        // Backend fault after the button-down physically landed: the
        // panic surfaces as the command error, but the button-up is
        // attempted first and the held-input notes stay balanced —
        // otherwise the button stays held (a phantom drag) while
        // playback continues with the next command.
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        host.panic_on_mouse_down.store(true, Ordering::Relaxed);
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut m, 0, &commands, &host, &mut playback, &settings)
        }));
        assert!(r.is_err());
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["mouse:LeftButtonDown:0", "mouse:LeftButtonUp:0"]
        );
        assert_eq!(
            playback.noted_buttons,
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );

        // A bare button-down that panics stays registered (note goes
        // out before injection), so the stop cleanup can release
        // the physically-held button; no auto-release here, a drag
        // may legitimately continue.
        let host = mock_host();
        host.panic_on_mouse_down.store(true, Ordering::Relaxed);
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            mouse_event_code: MouseEventCodes::LeftButtonDown,
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut m, 0, &commands, &host, &mut playback, &settings)
        }));
        assert!(r.is_err());
        assert_eq!(*host.events.lock().unwrap(), vec!["mouse:LeftButtonDown:0"]);
        assert_eq!(
            playback.noted_buttons,
            vec![MouseEventCodes::LeftButtonDown]
        );

        // A click whose button-up panics retries the release once;
        // when that also faults the down stays registered (no up
        // note) so the stop cleanup retries it instead of the
        // registry believing the button was released.
        let host = mock_host();
        host.panic_on_mouse_up.store(true, Ordering::Relaxed);
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut m, 0, &commands, &host, &mut playback, &settings)
        }));
        assert!(r.is_err());
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![
                "mouse:LeftButtonDown:0",
                "mouse:LeftButtonUp:0",
                "mouse:LeftButtonUp:0",
            ]
        );
        // Down noted before AND after injection (stop-race guard);
        // no up note, so the registry still holds the button.
        assert_eq!(
            playback.noted_buttons,
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonDown,
            ]
        );
    }

    #[test]
    fn mouse_click_honors_swapped_buttons() {
        let commands = Vec::new();
        let mut host = mock_host();
        host.swapped = true;
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = MouseCommand {
            mouse_x: 0,
            mouse_y: 0,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![
                "cursor:0,0",
                "mouse:RightButtonDown:0",
                "mouse:RightButtonUp:0"
            ]
        );

        // RightClick inverts the other way.
        let mut host2 = mock_host();
        host2.swapped = true;
        let mut m2 = MouseCommand {
            mouse_event_code: MouseEventCodes::RightClick,
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        run(&mut m2, 0, &commands, &host2, &mut playback, &settings);
        assert_eq!(
            *host2.events.lock().unwrap(),
            vec!["mouse:LeftButtonDown:0", "mouse:LeftButtonUp:0"]
        );
    }

    #[test]
    fn mouse_wheel_sends_delta_times_120() {
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = MouseCommand {
            mouse_event_code: MouseEventCodes::Wheel,
            wheel_delta: -2,
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.events.lock().unwrap(), vec!["mouse:Wheel:-240"]);
    }

    #[test]
    fn mouse_horizontal_wheel_sends_delta_times_120() {
        // Recording produces HorizontalWheel commands and every
        // backend can inject them, so playback must not drop them.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = MouseCommand {
            mouse_event_code: MouseEventCodes::HorizontalWheel,
            wheel_delta: 2,
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["mouse:HorizontalWheel:240"]
        );
    }

    #[test]
    fn mouse_relative_coordinate_modes() {
        let commands = Vec::new();
        let settings = Settings::default();

        // R = relative to foreground window rect.
        let mut host = mock_host();
        host.fg_rect = Some(Rect::new(1000, 500, 1900, 1300));
        *host.cursor.lock().unwrap() = Some((50, 60));
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            coordinates_mode: CoordinatesMode::RelativeToForegroundWnd,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((1010, 520)));

        // C = relative to current cursor position.
        let host = mock_host();
        *host.cursor.lock().unwrap() = Some((50, 60));
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            coordinates_mode: CoordinatesMode::RelativeToCurrentMousePosition,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((60, 80)));
    }

    #[test]
    fn mouse_relative_to_current_unknown_cursor_warns_and_does_not_move() {
        // Hosts that cannot query the cursor (Wayland portal before
        // the first injected move, headless) report `None`. Anchoring
        // the relative offset at (0, 0) teleported the cursor to the
        // screen corner — and a following click landed there. The
        // move must be skipped with a queued warning instead, like
        // the foreground-window arm when its rect query fails; the
        // button event itself still runs at the real cursor.
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host(); // cursor: None (unknown)
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            mouse_event_code: MouseEventCodes::Click,
            coordinates_mode: CoordinatesMode::RelativeToCurrentMousePosition,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), None, "no corner teleport");
        assert!(
            !host
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.starts_with("cursor:")),
            "events: {:?}",
            host.events.lock().unwrap()
        );
        let warnings = host.warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "relative-mouse-cursor-unknown");
    }

    #[test]
    fn mouse_relative_unknown_cursor_warning_rearms_after_known() {
        // Unknown -> known -> unknown: the second loss warns
        // again; consecutive unknowns warn once.
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            mouse_event_code: MouseEventCodes::Click,
            coordinates_mode: CoordinatesMode::RelativeToCurrentMousePosition,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.warnings.lock().unwrap().len(), 1);
        *host.cursor.lock().unwrap() = Some((100, 100));
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((110, 120)));
        *host.cursor.lock().unwrap() = None;
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.warnings.lock().unwrap().len(), 2);
    }

    #[test]
    fn mouse_relative_stop_mid_query_or_inject_stays_silent_and_still() {
        // A stop landing while the cursor query (or the move
        // injection) is in flight aborts the command: no warning
        // dialog for the aborted relative move, no move after
        // the abort, and no button event trailing the move.
        // The suppressed warning must not consume the one-time
        // dedup slot — the next unstopped unknown cursor still
        // warns, like the clipboard write-failure warnings.
        let commands = Vec::new();
        let settings = Settings::default();

        // Unknown cursor, stop flips during the query.
        let host = mock_host();
        let mut playback = mock_playback();
        *host.stop_on_query.lock().unwrap() = Some(Arc::clone(&playback.stopped));
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            mouse_event_code: MouseEventCodes::Click,
            coordinates_mode: CoordinatesMode::RelativeToCurrentMousePosition,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert!(host.events.lock().unwrap().is_empty());
        assert!(host.warnings.lock().unwrap().is_empty());
        // Unstopped again: the real warning still surfaces.
        *host.stop_on_query.lock().unwrap() = None;
        playback.stopped.store(false, Ordering::Relaxed);
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.warnings.lock().unwrap().len(), 1);

        // Known cursor, stop flips during the query: no move,
        // no click — but the observed known cursor still
        // re-arms the warning for a later loss.
        *host.cursor.lock().unwrap() = Some((100, 100));
        host.events.lock().unwrap().clear();
        *host.stop_on_query.lock().unwrap() = Some(Arc::clone(&playback.stopped));
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((100, 100)));
        assert!(
            !host
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.starts_with("mouse:")),
            "events: {:?}",
            host.events.lock().unwrap()
        );
        *host.stop_on_query.lock().unwrap() = None;
        playback.stopped.store(false, Ordering::Relaxed);
        *host.cursor.lock().unwrap() = None;
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.warnings.lock().unwrap().len(), 2);

        // Stop flips during the move injection itself: the
        // move already landed, but the click must not follow.
        let host = mock_host();
        *host.cursor.lock().unwrap() = Some((100, 100));
        let mut playback = mock_playback();
        *host.stop_on_cursor_set.lock().unwrap() = Some(Arc::clone(&playback.stopped));
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["cursor:110,120".to_string()]
        );

        // Foreground-relative: stop flips during the rect
        // query, so neither the move nor the click runs.
        let mut host = mock_host();
        host.fg_rect = Some(Rect::new(1000, 500, 1900, 1300));
        let mut playback = mock_playback();
        *host.stop_on_query.lock().unwrap() = Some(Arc::clone(&playback.stopped));
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            mouse_event_code: MouseEventCodes::Click,
            coordinates_mode: CoordinatesMode::RelativeToForegroundWnd,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert!(host.events.lock().unwrap().is_empty());

        // Already stopped at dispatch: an absolute click does
        // nothing at all, like SET/CLEAR CLIPBOARD.
        let host = mock_host();
        let mut playback = mock_playback();
        playback.stopped.store(true, Ordering::Relaxed);
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            mouse_event_code: MouseEventCodes::Click,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert!(host.events.lock().unwrap().is_empty());
        assert!(host.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn mouse_boundary_wheel_delta_overflow_wraps() {
        // `wheelDelta * 120` is unchecked C# int math: i32::MAX * 120
        // wraps to -120 and i32::MIN * 120 wraps to 0 — no panic, and
        // the sign flip is the specified behaviour, not a clamp.
        let commands = Vec::new();
        let settings = Settings::default();
        for (code, delta, sent) in [
            (MouseEventCodes::Wheel, i32::MAX, -120),
            (MouseEventCodes::Wheel, i32::MIN, 0),
            (MouseEventCodes::HorizontalWheel, i32::MAX, -120),
            (MouseEventCodes::HorizontalWheel, -1, -120),
        ] {
            let host = mock_host();
            let mut playback = mock_playback();
            let mut m = MouseCommand {
                mouse_event_code: code,
                wheel_delta: delta,
                use_current_position_ignore_xy: true,
                ..Default::default()
            };
            run(&mut m, 0, &commands, &host, &mut playback, &settings);
            assert_eq!(
                *host.events.lock().unwrap(),
                vec![format!("mouse:{}:{sent}", code.name())],
                "delta {delta}"
            );
        }
    }

    #[test]
    fn mouse_boundary_coordinate_offsets_wrap() {
        let commands = Vec::new();
        let settings = Settings::default();

        // Absolute negative coords (monitor left/above primary) pass
        // through untouched.
        let host = mock_host();
        let mut playback = mock_playback();
        let mut m = MouseCommand {
            mouse_x: -1920,
            mouse_y: -1080,
            mouse_event_code: MouseEventCodes::Move,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((-1920, -1080)));

        // C mode: cursor + offset wraps unchecked like C# int addition.
        let host = mock_host();
        *host.cursor.lock().unwrap() = Some((i32::MAX, i32::MIN));
        let mut m = MouseCommand {
            mouse_x: 1,
            mouse_y: -1,
            mouse_event_code: MouseEventCodes::Move,
            coordinates_mode: CoordinatesMode::RelativeToCurrentMousePosition,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((i32::MIN, i32::MAX)));

        // C mode with no readable cursor position skips the move
        // (with a warning) instead of anchoring at (0, 0) — see
        // mouse_relative_to_current_unknown_cursor_warns_and_does_not_move.

        // R mode with no foreground window moves absolutely (the
        // GetWindowRect-failure no-move arm needs the strict tri-state,
        // which this mock collapses to "no window").
        let host = mock_host();
        let mut m = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            mouse_event_code: MouseEventCodes::Move,
            coordinates_mode: CoordinatesMode::RelativeToForegroundWnd,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.cursor.lock().unwrap(), Some((10, 20)));

        // R mode: rect origin + offset wraps unchecked.
        let mut host = mock_host();
        host.fg_rect = Some(Rect::new(i32::MAX - 10, i32::MIN + 10, 0, 0));
        let mut m = MouseCommand {
            mouse_x: 20,
            mouse_y: -20,
            mouse_event_code: MouseEventCodes::Move,
            coordinates_mode: CoordinatesMode::RelativeToForegroundWnd,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.cursor.lock().unwrap(),
            Some((
                (i32::MAX - 10).wrapping_add(20),
                (i32::MIN + 10).wrapping_add(-20)
            ))
        );
    }

    #[test]
    fn mouse_boundary_middle_other_and_use_current() {
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        let mut playback = mock_playback();

        // Middle down/up dispatch verbatim (drag with the wheel button).
        for code in [
            MouseEventCodes::MiddleButtonDown,
            MouseEventCodes::MiddleButtonUp,
        ] {
            let mut m = MouseCommand {
                mouse_event_code: code,
                use_current_position_ignore_xy: true,
                ..Default::default()
            };
            run(&mut m, 0, &commands, &host, &mut playback, &settings);
        }
        // Recorded side buttons (WM_XBUTTONDOWN 523) position the cursor
        // but inject nothing — inert exactly like the reference, whose
        // MouseEventCodes has no XButton member.
        let mut m = MouseCommand {
            mouse_x: 3,
            mouse_y: 4,
            mouse_event_code: MouseEventCodes::Other(523),
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![
                "mouse:MiddleButtonDown:0",
                "mouse:MiddleButtonUp:0",
                "cursor:3,4"
            ]
        );

        // use-current skips positioning entirely, including the
        // randomize step — a stale out-of-range randomize value left in
        // the dialog must not panic a click-at-cursor command.
        let host = mock_host();
        let mut m = MouseCommand {
            mouse_x: 100,
            mouse_y: 100,
            mouse_event_code: MouseEventCodes::Move,
            use_current_position_ignore_xy: true,
            randomize_coordinates_by: 1 << 30,
            ..Default::default()
        };
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert!(host.events.lock().unwrap().is_empty());
    }

    #[test]
    fn mouse_boundary_shift_coordinates() {
        // Bulk-edit coordinate shift: C-mode (offset) commands are
        // skipped, absolute/R commands shift with unchecked wrap.
        let mut c = MouseCommand {
            mouse_x: 10,
            mouse_y: 20,
            coordinates_mode: CoordinatesMode::RelativeToCurrentMousePosition,
            ..Default::default()
        };
        c.shift_coordinates(5, -5);
        assert_eq!((c.mouse_x, c.mouse_y), (10, 20));

        let mut a = MouseCommand {
            mouse_x: i32::MAX,
            mouse_y: i32::MIN,
            ..Default::default()
        };
        a.shift_coordinates(1, -1);
        assert_eq!((a.mouse_x, a.mouse_y), (i32::MIN, i32::MAX));
    }

    #[test]
    fn keyboard_events() {
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();

        let mut k = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyDown,
        };
        run(&mut k, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.events.lock().unwrap(), vec!["key:65:KeyDown"]);

        let mut k = KeyboardCommand {
            key_code: 66,
            key_event_type: KeyboardEventType::KeyUp,
        };
        run(&mut k, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.events.lock().unwrap()[1], "key:66:KeyUp");

        let start = std::time::Instant::now();
        let mut k = KeyboardCommand {
            key_code: 67,
            key_event_type: KeyboardEventType::KeyPress,
        };
        run(&mut k, 0, &commands, &host, &mut playback, &settings);
        assert!(start.elapsed() >= Duration::from_millis(95));
        assert_eq!(
            &host.events.lock().unwrap()[2..],
            &["key:67:KeyDown", "key:67:KeyUp"]
        );
    }

    #[test]
    fn keyboard_out_of_range_key_code_is_skipped_with_warning() {
        // Key codes are byte values (0 = the unbound "none"), but
        // the loader accepts any integer in the `KeyCode<n>`
        // spelling. Handing an out-of-range code to a backend is
        // silently wrong: some backends drop it without a word,
        // and a backend that narrows it to a byte/word injects a
        // different key entirely (65601 narrows to 'A'). Playback
        // must skip the event, note nothing as held, and warn
        // once per distinct code instead.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();

        for (key_code, event) in [
            (65601, KeyboardEventType::KeyPress),
            (65601, KeyboardEventType::KeyPress),
            (-1, KeyboardEventType::KeyDown),
            (999, KeyboardEventType::KeyUp),
        ] {
            let start = std::time::Instant::now();
            let mut k = KeyboardCommand {
                key_code,
                key_event_type: event,
            };
            run(&mut k, 0, &commands, &host, &mut playback, &settings);
            assert!(
                start.elapsed() < Duration::from_millis(95),
                "{key_code} {event:?} still ran the press pause"
            );
        }
        assert!(
            host.events.lock().unwrap().is_empty(),
            "out-of-range codes reached the host: {:?}",
            host.events.lock().unwrap()
        );
        assert!(playback.noted_keys.is_empty());
        let warnings = host.warnings.lock().unwrap();
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        for code in ["65601", "-1", "999"] {
            assert!(
                warnings.iter().any(|(_, msg)| msg.contains(code)),
                "no warning naming {code}: {warnings:?}"
            );
        }
        drop(warnings);

        // The byte-range boundaries still reach the host: 255 is
        // an in-range code and 0 is the stored unbound "none".
        for key_code in [255, 0] {
            let mut k = KeyboardCommand {
                key_code,
                key_event_type: KeyboardEventType::KeyDown,
            };
            run(&mut k, 0, &commands, &host, &mut playback, &settings);
        }
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["key:255:KeyDown", "key:0:KeyDown"]
        );

        // A stop that already landed suppresses the warning too:
        // the user aborted, so a skipped release needs no dialog.
        let host = mock_host();
        let mut playback = mock_playback();
        playback.stopped.store(true, Ordering::Relaxed);
        let mut k = KeyboardCommand {
            key_code: 999,
            key_event_type: KeyboardEventType::KeyUp,
        };
        run(&mut k, 0, &commands, &host, &mut playback, &settings);
        assert!(host.events.lock().unwrap().is_empty());
        assert!(host.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn keyboard_stop_gate_blocks_new_down_but_still_releases() {
        // A stop that landed before dispatch must not still
        // inject a fresh KeyDown/KeyPress (or note a phantom
        // held key), like MOUSE. A bare KeyUp is the opposite:
        // it only releases a key pressed before the stop, so it
        // must still go out or the key stays stuck.
        let commands = Vec::new();
        let settings = Settings::default();

        for event in [KeyboardEventType::KeyDown, KeyboardEventType::KeyPress] {
            let host = mock_host();
            let mut playback = mock_playback();
            playback.stopped.store(true, Ordering::Relaxed);
            let mut k = KeyboardCommand {
                key_code: 65,
                key_event_type: event,
            };
            let start = std::time::Instant::now();
            run(&mut k, 0, &commands, &host, &mut playback, &settings);
            assert!(
                host.events.lock().unwrap().is_empty(),
                "{event:?} injected after stop: {:?}",
                host.events.lock().unwrap()
            );
            assert!(playback.noted_keys.is_empty(), "{event:?} noted after stop");
            assert!(
                start.elapsed() < Duration::from_millis(95),
                "{event:?} still ran the press pause after stop"
            );
        }

        // KeyUp after stop still releases.
        let host = mock_host();
        let mut playback = mock_playback();
        playback.stopped.store(true, Ordering::Relaxed);
        let mut k = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyUp,
        };
        run(&mut k, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.events.lock().unwrap(), vec!["key:65:KeyUp"]);
        assert_eq!(playback.noted_keys, vec![(65, KeyboardEventType::KeyUp)]);

        // Stop landing during a KeyPress down: the down already
        // landed, so the matching up must still follow.
        let host = mock_host();
        let mut playback = mock_playback();
        *host.stop_on_key_down.lock().unwrap() = Some(Arc::clone(&playback.stopped));
        let mut k = KeyboardCommand {
            key_code: 66,
            key_event_type: KeyboardEventType::KeyPress,
        };
        run(&mut k, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["key:66:KeyDown", "key:66:KeyUp"]
        );
        assert_eq!(
            playback.noted_keys,
            vec![
                (66, KeyboardEventType::KeyDown),
                (66, KeyboardEventType::KeyDown),
                (66, KeyboardEventType::KeyUp),
            ]
        );
    }

    #[test]
    fn keyboard_keypress_panic_still_releases_key() {
        // Backend fault after the KeyDown physically landed: the
        // panic surfaces as the command error, but the KeyUp is
        // attempted first and the held-input notes stay balanced —
        // otherwise the key (possibly a modifier) stays held while
        // playback continues with the next command.
        let commands = Vec::new();
        let host = mock_host();
        host.panic_on_key_down.store(true, Ordering::Relaxed);
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut k = KeyboardCommand {
            key_code: 162, // LCONTROL
            key_event_type: KeyboardEventType::KeyPress,
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut k, 0, &commands, &host, &mut playback, &settings)
        }));
        assert!(r.is_err());
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["key:162:KeyDown", "key:162:KeyUp"]
        );
        assert_eq!(
            playback.noted_keys,
            vec![
                (162, KeyboardEventType::KeyDown),
                (162, KeyboardEventType::KeyUp),
            ]
        );

        // A bare KeyDown that panics stays registered (note goes
        // out before injection), so the stop cleanup can release
        // the physically-held key.
        let host = mock_host();
        host.panic_on_key_down.store(true, Ordering::Relaxed);
        let mut playback = mock_playback();
        let mut k = KeyboardCommand {
            key_code: 16, // remapped to RSHIFT 161
            key_event_type: KeyboardEventType::KeyDown,
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut k, 0, &commands, &host, &mut playback, &settings)
        }));
        assert!(r.is_err());
        assert_eq!(playback.noted_keys, vec![(161, KeyboardEventType::KeyDown)]);
    }

    #[test]
    fn paste_sends_control_v_sequence() {
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut p = PasteCommand;
        run(&mut p, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![
                "keybd:162:KeyDown",
                "keybd:86:KeyDown",
                "keybd:86:KeyUp",
                "keybd:162:KeyUp",
            ]
        );
    }

    #[test]
    fn type_text_clipboard_dance_order() {
        let commands = Vec::new();
        let host = mock_host();
        *host.clipboard.lock().unwrap() = Some("old".to_string());
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut t = TypeTextCommand {
            text: "hi".to_string(),
        };
        run(&mut t, 0, &commands, &host, &mut playback, &settings);
        // clear -> set -> Ctrl+V -> restore set (snapshot/verify reads are
        // &self and unlogged).
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![
                "clip:clear",
                "clip:set:hi",
                "keybd:162:KeyDown",
                "keybd:86:KeyDown",
                "keybd:86:KeyUp",
                "keybd:162:KeyUp",
                "clip:set:old",
            ]
        );
        assert_eq!(host.clipboard.lock().unwrap().as_deref(), Some("old"));
    }

    #[test]
    fn type_text_empty_is_noop() {
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut t = TypeTextCommand {
            text: String::new(),
        };
        run(&mut t, 0, &commands, &host, &mut playback, &settings);
        assert!(host.events.lock().unwrap().is_empty());
    }

    #[test]
    fn set_clipboard_lone_colon_middle_field_round_trips() {
        // Same middle-field shape as IF CLIPBOARD: a lone ":"
        // re-splits to itself and the flag/prompt fields after it
        // stay put.
        let c = SetClipboardCommand::new(":");
        let line = c.to_line();
        let cmds = crate::mcr::parse_commands(&line).unwrap();
        assert_eq!(cmds.len(), 1, "line `{line}`");
        assert_eq!(
            cmds[0].lock().unwrap().describe(),
            vec!["SET CLIPBOARD".to_string(), ":".to_string()]
        );
        assert_eq!(cmds[0].lock().unwrap().to_line(), line);
    }

    #[test]
    fn set_clipboard_overlapping_separator_text_survives_save_reload() {
        // A hand-authored line can load a stored text carrying
        // overlapping separators ("a : : 1"): the parser anchors
        // the flag field and re-joins the text. The plain escape
        // chain writes it back as "a :: : 1", which re-splits
        // with the text's own "1" in the flag position — the
        // reload flips to prompt mode, clears the text and
        // shifts the prompt. The writer must pick an encoding
        // of the same text that reloads with flag/prompt intact.
        let loaded = crate::mcr::parse_commands("SET CLIPBOARD : a : :: 1 : 0 : note\n").unwrap();
        assert_eq!(
            loaded[0].lock().unwrap().describe(),
            vec!["SET CLIPBOARD".to_string(), "a : : 1".to_string()]
        );
        for (text, prompt) in [
            ("a : : 1", "note"),
            ("a : : 0", "note"),
            ("x : : 1", "Please enter the text to store in clipboard:"),
            ("a : : 1", "0 : x"),
            ("a : : b : : 1", "note"),
        ] {
            let mut c = SetClipboardCommand::new(text);
            c.prompt_text = prompt.to_string();
            let line = c.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            let reloaded = cmds[0].lock().unwrap();
            assert_eq!(
                reloaded.describe(),
                vec!["SET CLIPBOARD".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            match reloaded.edit_dialog_fields() {
                Some(crate::command::EditDialogFields::SetClipboard(f)) => {
                    assert!(!f.prompt_for_value, "text {text:?} line `{line}`");
                    assert_eq!(f.prompt_text, prompt, "text {text:?} line `{line}`");
                }
                other => panic!("unexpected fields {other:?} for line `{line}`"),
            }
            // Re-saving the reloaded command is a fixed point.
            assert_eq!(reloaded.to_line(), line, "text {text:?}");
        }
    }

    #[test]
    fn type_text_trailing_colon_and_padding_survive_save_reload() {
        // The line parser strips one trailing " :" before splitting
        // fields, so a text ending in " :" (or consisting of just
        // ":") used to lose its tail on save/reload — ":" vanished
        // as a command entirely. Leading/trailing padding and a
        // whitespace-only text are real payload, not empty text.
        for text in [
            ":",
            " :",
            "abc :",
            "a : :",
            "time is 12 :",
            " ",
            "  padded  ",
            "\t",
            "family \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} :",
        ] {
            let t = TypeTextCommand {
                text: text.to_string(),
            };
            let line = t.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            assert_eq!(
                cmds[0].lock().unwrap().describe(),
                vec!["TYPE TEXT".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            // Re-saving the reloaded command is a fixed point.
            assert_eq!(cmds[0].lock().unwrap().to_line(), line, "text {text:?}");
        }
    }

    #[test]
    fn type_text_trailing_nul_survives_save_reload() {
        // A trailing NUL is payload once loaded (a hand-authored
        // line shields it behind the sacrificial " :" the loader
        // strips, e.g. `TYPE TEXT : abc\0 :` loads "abc\0"), but
        // the writer emitted it raw at the end of the line, where
        // the loader's line-boundary NUL strip ate it on the next
        // save/reload — and for ":\0" the strip then exposed a
        // trailing " :" whose own strip ate the separator, so the
        // whole command vanished. The writer must shield a
        // trailing NUL behind the same sacrificial suffix.
        let loaded = crate::mcr::parse_commands("TYPE TEXT : abc\0 :\n").unwrap();
        assert_eq!(
            loaded[0].lock().unwrap().describe(),
            vec!["TYPE TEXT".to_string(), "abc\0".to_string()]
        );
        for text in [
            "abc\0",
            ":\0",
            "\0",
            "a :\0",
            "abc\0\0",
            "a : : :: b\0",
            "line\r\nend\0",
        ] {
            let t = TypeTextCommand {
                text: text.to_string(),
            };
            let line = t.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            assert_eq!(
                cmds[0].lock().unwrap().describe(),
                vec!["TYPE TEXT".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            // Re-saving the reloaded command is a fixed point.
            assert_eq!(cmds[0].lock().unwrap().to_line(), line, "text {text:?}");
        }
    }

    #[test]
    fn type_text_overlapping_separator_spelling_survives_save_reload() {
        // A hand-authored line whose tail re-joins and unescapes to
        // a text carrying both " : " and a literal " :: " in
        // overlapping positions: the plain escape chain replaces
        // only the first, non-overlapping " : ", leaving the
        // literal " :: " for the loader to unescape into " : " —
        // so a plain save/reload silently changed the typed text
        // ("a : : :: b" came back "a : : : b") and the edit dialog
        // refused an untouched OK on the loaded value. The writer
        // must pick an encoding the loader reads back exactly.
        let loaded = crate::mcr::parse_commands("TYPE TEXT : a : :: :: b\n").unwrap();
        assert_eq!(
            loaded[0].lock().unwrap().describe(),
            vec!["TYPE TEXT".to_string(), "a : : :: b".to_string()]
        );
        for text in [
            "a : : :: b",
            " : : :: ",
            "x : : :: y",
            "a\r\nb : : :: c",
            "a : : :: b : : :: c",
        ] {
            let t = TypeTextCommand {
                text: text.to_string(),
            };
            let line = t.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            assert_eq!(
                cmds[0].lock().unwrap().describe(),
                vec!["TYPE TEXT".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            // Re-saving the reloaded command is a fixed point.
            assert_eq!(cmds[0].lock().unwrap().to_line(), line, "text {text:?}");
        }
    }

    #[test]
    fn type_text_whitespace_control_and_percent_spelling_paste_verbatim() {
        // Whitespace-only is not empty, control characters and
        // ZWJ/combining sequences paste byte-for-byte, and no
        // `%VAR%` layer expands undefined, nested or `%%`-escaped
        // spellings.
        let commands = Vec::new();
        let settings = Settings::default();
        for text in [
            " \t ",
            "\u{1}\u{1B}\u{7F}",
            "e\u{301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \u{1F1FB}\u{1F1F3}",
            "%OPENREC_DEFINITELY_MISSING% %%OPENREC_TEST_LITERAL%% %%",
        ] {
            let host = mock_host();
            let mut playback = mock_playback();
            let mut t = TypeTextCommand {
                text: text.to_string(),
            };
            run(&mut t, 0, &commands, &host, &mut playback, &settings);
            assert!(
                host.events
                    .lock()
                    .unwrap()
                    .contains(&format!("clip:set:{text}")),
                "text {text:?} events {:?}",
                host.events.lock().unwrap()
            );
        }
    }

    #[test]
    fn type_environment_runner_env_value_is_date_format() {
        // `extp_etl` `TypeEnvirVar` (compiled-runner mode): the env
        // var's VALUE is a .NET date-format string —
        // `DateTime.Now.ToString(value ?? "")`.
        let _format = EnvVar::set("OPENREC_TEST_FORMAT", "HH:mm");
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut e = TypeEnvironmentCommand {
            var_name: "OPENREC_TEST_FORMAT".to_string(),
        };
        run_mode(&mut e, 0, &commands, &host, &mut playback, &settings, true);
        // Typed text is the current time formatted "HH:mm" (00-23:00-59).
        let clip = host.clipboard.lock().unwrap().clone().unwrap();
        let bytes = clip.as_bytes();
        assert_eq!(clip.len(), 5, "clip {clip:?}");
        assert!(bytes[0].is_ascii_digit() && bytes[1].is_ascii_digit());
        assert_eq!(bytes[2], b':');
        assert!(bytes[3].is_ascii_digit() && bytes[4].is_ascii_digit());

        // Undefined var -> types nothing, never the current
        // date/time an empty format string would produce.
        let host2 = mock_host();
        let mut e2 = TypeEnvironmentCommand {
            var_name: "OPENREC_DEFINITELY_MISSING".to_string(),
        };
        run_mode(
            &mut e2,
            0,
            &commands,
            &host2,
            &mut playback,
            &settings,
            true,
        );
        assert_eq!(host2.clipboard.lock().unwrap().as_deref(), Some(""));

        // Defined-but-empty is the same empty payload, silently:
        // it must not fall into the empty-format date either, in
        // runner or app mode, and it raises no undefined warning.
        let _empty = EnvVar::set("OPENREC_TEST_EMPTY", "");
        for compiled in [true, false] {
            let host3 = mock_host();
            // Seed a readable clipboard so the snapshot dance does
            // not add its own unreadable-snapshot warning; the
            // staged empty payload is then visible in the events
            // before the snapshot is restored over it.
            *host3.clipboard.lock().unwrap() = Some("old".to_string());
            let mut e3 = TypeEnvironmentCommand {
                var_name: "OPENREC_TEST_EMPTY".to_string(),
            };
            run_mode(
                &mut e3,
                0,
                &commands,
                &host3,
                &mut playback,
                &settings,
                compiled,
            );
            assert!(
                host3
                    .events
                    .lock()
                    .unwrap()
                    .contains(&"clip:set:".to_string()),
                "compiled={compiled} events {:?}",
                host3.events.lock().unwrap()
            );
            assert!(
                host3.warnings.lock().unwrap().is_empty(),
                "compiled={compiled} warnings {:?}",
                host3.warnings.lock().unwrap()
            );
        }
    }

    #[test]
    fn type_environment_app_pastes_raw_env_value() {
        // `reference/MacroRecorder` + `MacroLauncher` `TypeEnvirVar`:
        // the env var's raw VALUE is pasted verbatim — no date
        // formatting (the reference implementation matches this tree).
        let _raw = EnvVar::set("OPENREC_TEST_RAW", "not a date: 42");
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut e = TypeEnvironmentCommand {
            var_name: "OPENREC_TEST_RAW".to_string(),
        };
        run(&mut e, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            host.clipboard.lock().unwrap().as_deref(),
            Some("not a date: 42")
        );

        // Missing var -> empty string is still pasted (clipboard dance
        // runs with an empty payload, like the specified).
        let host2 = mock_host();
        let mut e2 = TypeEnvironmentCommand {
            var_name: "OPENREC_DEFINITELY_MISSING".to_string(),
        };
        run(&mut e2, 0, &commands, &host2, &mut playback, &settings);
        assert_eq!(host2.clipboard.lock().unwrap().as_deref(), Some(""));
    }

    #[test]
    fn type_environment_value_verbatim_and_reread_each_run() {
        // No expansion layer exists anywhere in the macro text
        // fields: the env VALUE is pasted byte-for-byte — newlines,
        // quotes, a nested `%HOME%` spelling and `%%` stay literal —
        // and the variable is re-read on every run, so a value that
        // changes mid-playback is picked up by the next command.
        let guard = EnvVar::set(
            "OPENREC_TEST_VERBATIM",
            "dòng 1\n\"quoted\" %HOME% %% {brace}",
        );
        let commands = Vec::new();
        let settings = Settings::default();
        let mut playback = mock_playback();
        let mut e = TypeEnvironmentCommand {
            var_name: "OPENREC_TEST_VERBATIM".to_string(),
        };
        let host = mock_host();
        run(&mut e, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            host.clipboard.lock().unwrap().as_deref(),
            Some("dòng 1\n\"quoted\" %HOME% %% {brace}")
        );

        std::env::set_var("OPENREC_TEST_VERBATIM", "changed");
        let host2 = mock_host();
        run(&mut e, 0, &commands, &host2, &mut playback, &settings);
        assert_eq!(host2.clipboard.lock().unwrap().as_deref(), Some("changed"));
        drop(guard);
    }

    #[test]
    fn type_text_percent_var_spelling_stays_literal() {
        // Consistency pin: `%VAR%` in a plain text field is NOT
        // expanded even when the variable exists — TYPE ENVIRONMENT
        // is the only env-reading command.
        let _guard = EnvVar::set("OPENREC_TEST_LITERAL", "expanded");
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut t = TypeTextCommand {
            text: "%OPENREC_TEST_LITERAL% %%".to_string(),
        };
        run(&mut t, 0, &commands, &host, &mut playback, &settings);
        assert!(
            host.events
                .lock()
                .unwrap()
                .contains(&"clip:set:%OPENREC_TEST_LITERAL% %%".to_string()),
            "events {:?}",
            host.events.lock().unwrap()
        );
    }

    #[test]
    fn type_environment_name_edges_read_as_unset() {
        // Names .NET `GetEnvironmentVariable` answers with null —
        // containing `=` or NUL (which would panic `var_os`), or the
        // `%NAME%` spelling users may type expecting expansion —
        // paste the empty string instead of panicking or expanding.
        // A Unicode name resolves exactly as authored.
        let _unicode = EnvVar::set("OPENREC_TIẾNG", "unicode-name");
        let commands = Vec::new();
        let settings = Settings::default();
        let mut playback = mock_playback();
        for (name, expected) in [
            ("OPENREC=A", ""),
            ("OPENREC\0A", ""),
            ("%OPENREC_TIẾNG%", ""),
            ("OPENREC_TIẾNG", "unicode-name"),
        ] {
            let host = mock_host();
            let mut e = TypeEnvironmentCommand {
                var_name: name.to_string(),
            };
            run(&mut e, 0, &commands, &host, &mut playback, &settings);
            assert_eq!(
                host.clipboard.lock().unwrap().as_deref(),
                Some(expected),
                "name {name:?}"
            );
        }
        // Case sensitivity follows the OS env block, like .NET:
        // exact on Unix (Windows folds case in the OS itself).
        #[cfg(unix)]
        {
            let host = mock_host();
            let mut e = TypeEnvironmentCommand {
                var_name: "openrec_tiếng".to_string(),
            };
            run(&mut e, 0, &commands, &host, &mut playback, &settings);
            assert_eq!(host.clipboard.lock().unwrap().as_deref(), Some(""));
        }
    }

    #[test]
    fn type_environment_undefined_warns_once_and_rearms() {
        // Regression: an undefined variable typed the empty string
        // silently, so a typo'd name (or a macro moved from a
        // machine where the variable exists) read as a hang.
        // Semantics stay — empty is still pasted — but the skip
        // warns once per name, a defined variable re-arms it, and
        // a stopped playback stays silent.
        let commands = Vec::new();
        let settings = Settings::default();
        let mut playback = mock_playback();
        let host = mock_host();
        // Seed a readable clipboard so the snapshot dance does
        // not add its own unreadable-snapshot warning.
        *host.clipboard.lock().unwrap() = Some("old".to_string());
        let mut e = TypeEnvironmentCommand {
            var_name: "OPENREC_TEST_UNDEFINED_WARN".to_string(),
        };
        run(&mut e, 0, &commands, &host, &mut playback, &settings);
        run(&mut e, 0, &commands, &host, &mut playback, &settings);
        {
            let warnings = host.warnings.lock().unwrap();
            assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
            assert_eq!(warnings[0].0, "type-environment-variable-undefined");
            assert!(
                warnings[0].1.contains("OPENREC_TEST_UNDEFINED_WARN")
                    && warnings[0].1.contains("typed nothing"),
                "warning {:?}",
                warnings[0].1
            );
        }

        // Defined-but-empty is authored behaviour: no warning,
        // and it re-arms so a later undefined run warns again.
        {
            let _guard = EnvVar::set("OPENREC_TEST_UNDEFINED_WARN", "");
            run(&mut e, 0, &commands, &host, &mut playback, &settings);
            assert_eq!(host.warnings.lock().unwrap().len(), 1);
        }
        run(&mut e, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.warnings.lock().unwrap().len(), 2);

        // Compiled-runner mode types nothing for an undefined
        // variable, exactly like the app path; the warning must
        // say so, and a stop that landed before dispatch must not
        // warn at all.
        let host2 = mock_host();
        *host2.clipboard.lock().unwrap() = Some("old".to_string());
        run_mode(&mut e, 0, &commands, &host2, &mut playback, &settings, true);
        {
            let warnings = host2.warnings.lock().unwrap();
            assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
            assert!(
                warnings[0].1.contains("typed nothing"),
                "warning {:?}",
                warnings[0].1
            );
        }
        let host3 = mock_host();
        *host3.clipboard.lock().unwrap() = Some("old".to_string());
        playback.stopped.store(true, Ordering::Relaxed);
        run(&mut e, 0, &commands, &host3, &mut playback, &settings);
        assert!(host3.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn set_clipboard_prompt_and_plain() {
        let commands = Vec::new();
        let settings = Settings::default();

        // Prompt enabled -> playback.prompt_string supplies the text.
        let host = mock_host();
        let mut playback = mock_playback();
        let mut s = SetClipboardCommand::new("ignored");
        s.set_prompt_for_value(true);
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.clipboard.lock().unwrap().as_deref(), Some("entered"));
        assert_eq!(s.text(), "entered");
        // The entered value is for this run only: it must not be
        // serialised into the macro on a later save (the loader
        // would clear it anyway), shown in the command list, or
        // prefilled into the edit dialog.
        assert_eq!(
            s.to_line(),
            "SET CLIPBOARD :  : 1 : Please enter the text to store in clipboard:"
        );
        assert_eq!(
            s.describe(),
            vec!["SET CLIPBOARD".to_string(), String::new()]
        );
        match s.edit_dialog_fields() {
            Some(crate::command::EditDialogFields::SetClipboard(f)) => {
                assert_eq!(f.text, "");
                assert!(f.prompt_for_value);
            }
            other => panic!("expected SetClipboard fields, got {other:?}"),
        }

        // Plain set.
        let host2 = mock_host();
        let mut s2 = SetClipboardCommand::new("plain");
        run(&mut s2, 0, &commands, &host2, &mut playback, &settings);
        assert_eq!(host2.clipboard.lock().unwrap().as_deref(), Some("plain"));
    }

    #[test]
    fn set_clipboard_prompt_normalizes_line_endings() {
        // The multiline prompt editor returns LF for typed/pasted
        // lines and may keep a lone CR; the explicit text form
        // stores CRLF, so a prompted value must land on the
        // clipboard with CRLF too instead of whichever spelling
        // the editor produced. Existing CRLF stays single, and
        // consecutive breaks stay consecutive.
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        let mut playback = mock_playback();
        playback.prompt = "a\nb\rc\r\nd\n\re".to_string();
        let mut s = SetClipboardCommand::new("ignored");
        s.set_prompt_for_value(true);
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            host.clipboard.lock().unwrap().as_deref(),
            Some("a\r\nb\r\nc\r\nd\r\n\r\ne")
        );
        assert_eq!(s.text(), "a\r\nb\r\nc\r\nd\r\n\r\ne");
        // Still masked from serialisation like any prompted value.
        assert_eq!(
            s.to_line(),
            "SET CLIPBOARD :  : 1 : Please enter the text to store in clipboard:"
        );
    }

    #[test]
    fn set_clipboard_write_failure_warns_and_clear_respects_stop() {
        let commands = Vec::new();
        let settings = Settings::default();

        // Contended clipboard: the write is never issued, the old
        // contents stay, and the failure is surfaced once instead
        // of the next PASTE silently pasting stale text.
        let host = mock_host();
        *host.clipboard.lock().unwrap() = Some("old".to_string());
        host.clipboard_gate_free.store(false, Ordering::Relaxed);
        let mut playback = mock_playback();
        let mut s = SetClipboardCommand::new("new");
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.clipboard.lock().unwrap().as_deref(), Some("old"));
        let warnings = host.warnings.lock().unwrap().clone();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "set-clipboard-write-failed");
        assert!(!warnings[0].1.contains("new"));

        // Already stopped: no prompt, no write, no warning — and
        // CLEAR CLIPBOARD must not destroy the clipboard either.
        let host2 = mock_host();
        *host2.clipboard.lock().unwrap() = Some("keep".to_string());
        let mut playback2 = mock_playback();
        playback2.stopped.store(true, Ordering::Relaxed);
        let mut s2 = SetClipboardCommand::new("ignored");
        s2.set_prompt_for_value(true);
        run(&mut s2, 0, &commands, &host2, &mut playback2, &settings);
        assert_eq!(s2.text(), "");
        let mut clear = ClearClipboardCommand;
        run(&mut clear, 0, &commands, &host2, &mut playback2, &settings);
        assert_eq!(host2.clipboard.lock().unwrap().as_deref(), Some("keep"));
        assert!(host2.events.lock().unwrap().is_empty());
        assert!(host2.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn increment_clipboard_only_on_parse() {
        let commands = Vec::new();
        let settings = Settings::default();

        let host = mock_host();
        *host.clipboard.lock().unwrap() = Some("41".to_string());
        let mut playback = mock_playback();
        let mut i = IncrementClipboardCommand { value: 1 };
        run(&mut i, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(host.clipboard.lock().unwrap().as_deref(), Some("42"));

        let host2 = mock_host();
        *host2.clipboard.lock().unwrap() = Some("abc".to_string());
        let mut i2 = IncrementClipboardCommand { value: 1 };
        run(&mut i2, 0, &commands, &host2, &mut playback, &settings);
        assert_eq!(host2.clipboard.lock().unwrap().as_deref(), Some("abc"));
        assert!(!host2
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.starts_with("clip:set:")));
    }

    #[test]
    fn clear_clipboard() {
        let commands = Vec::new();
        let host = mock_host();
        *host.clipboard.lock().unwrap() = Some("x".to_string());
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut c = ClearClipboardCommand;
        run(&mut c, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(*host.clipboard.lock().unwrap(), None);
        assert_eq!(*host.events.lock().unwrap(), vec!["clip:clear"]);
        // Success queues no warning.
        assert!(host.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn clear_clipboard_failure_warns_once_and_keeps_contents() {
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        *host.clipboard.lock().unwrap() = Some("keep".to_string());
        host.clipboard_clear_fails.store(true, Ordering::Relaxed);
        let mut playback = mock_playback();
        // Twice: the failure surfaces once, not per command, and
        // the old contents stay (the next PASTE would paste them).
        for _ in 0..2 {
            let mut c = ClearClipboardCommand;
            run(&mut c, 0, &commands, &host, &mut playback, &settings);
        }
        assert_eq!(host.clipboard.lock().unwrap().as_deref(), Some("keep"));
        let warnings = host.warnings.lock().unwrap().clone();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "clear-clipboard-write-failed");
        assert!(!warnings[0].1.contains("keep"));
    }

    #[test]
    fn set_and_clear_clipboard_warnings_rearm_after_success() {
        // SET/CLEAR failure warnings used to latch for the
        // host's lifetime: after the clipboard demonstrably
        // worked again, a second failure stayed silent. A
        // landed write/clear now re-arms its warning; repeats
        // with no success between still warn once.
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        let mut playback = mock_playback();
        let warn_keys = |host: &MockHost| {
            host.warnings
                .lock()
                .unwrap()
                .iter()
                .map(|w| w.0.clone())
                .collect::<Vec<_>>()
        };

        host.clipboard_gate_free.store(false, Ordering::Relaxed);
        for _ in 0..2 {
            let mut s = SetClipboardCommand::new("new");
            run(&mut s, 0, &commands, &host, &mut playback, &settings);
        }
        assert_eq!(warn_keys(&host), vec!["set-clipboard-write-failed"]);
        host.clipboard_gate_free.store(true, Ordering::Relaxed);
        let mut s = SetClipboardCommand::new("new");
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        host.clipboard_gate_free.store(false, Ordering::Relaxed);
        let mut s = SetClipboardCommand::new("newer");
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            warn_keys(&host),
            vec!["set-clipboard-write-failed", "set-clipboard-write-failed"]
        );

        host.clipboard_clear_fails.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            let mut c = ClearClipboardCommand;
            run(&mut c, 0, &commands, &host, &mut playback, &settings);
        }
        assert_eq!(
            warn_keys(&host),
            vec![
                "set-clipboard-write-failed",
                "set-clipboard-write-failed",
                "clear-clipboard-write-failed"
            ]
        );
        host.clipboard_clear_fails.store(false, Ordering::Relaxed);
        let mut c = ClearClipboardCommand;
        run(&mut c, 0, &commands, &host, &mut playback, &settings);
        host.clipboard_clear_fails.store(true, Ordering::Relaxed);
        let mut c = ClearClipboardCommand;
        run(&mut c, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            warn_keys(&host),
            vec![
                "set-clipboard-write-failed",
                "set-clipboard-write-failed",
                "clear-clipboard-write-failed",
                "clear-clipboard-write-failed"
            ]
        );
    }

    #[test]
    fn set_and_clear_clipboard_warnings_rearm_each_other() {
        // A landed SET proves the clipboard opens for writing
        // again, and a landed CLEAR proves the same for a write:
        // each must re-arm the other's failure warning, or a
        // second failure after the intervening success stays
        // latched silent and the next PASTE pastes stale text
        // with no clue why.
        let commands = Vec::new();
        let settings = Settings::default();
        let host = mock_host();
        let mut playback = mock_playback();
        let warn_keys = |host: &MockHost| {
            host.warnings
                .lock()
                .unwrap()
                .iter()
                .map(|w| w.0.clone())
                .collect::<Vec<_>>()
        };

        // CLEAR fails, SET lands, CLEAR fails again: warns twice.
        host.clipboard_clear_fails.store(true, Ordering::Relaxed);
        let mut c = ClearClipboardCommand;
        run(&mut c, 0, &commands, &host, &mut playback, &settings);
        let mut s = SetClipboardCommand::new("new");
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        let mut c = ClearClipboardCommand;
        run(&mut c, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            warn_keys(&host),
            vec![
                "clear-clipboard-write-failed",
                "clear-clipboard-write-failed"
            ]
        );

        // SET fails (contended gate), CLEAR lands, SET fails
        // again: warns twice.
        host.clipboard_clear_fails.store(false, Ordering::Relaxed);
        host.clipboard_gate_free.store(false, Ordering::Relaxed);
        let mut s = SetClipboardCommand::new("newer");
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        let mut c = ClearClipboardCommand;
        run(&mut c, 0, &commands, &host, &mut playback, &settings);
        let mut s = SetClipboardCommand::new("newest");
        run(&mut s, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            warn_keys(&host),
            vec![
                "clear-clipboard-write-failed",
                "clear-clipboard-write-failed",
                "set-clipboard-write-failed",
                "set-clipboard-write-failed"
            ]
        );
    }

    // ---------- date formatting ----------

    #[test]
    fn dotnet_date_format_translation() {
        // Fixed timestamp: 2026-11-11 15:04:05 UTC-ish; just check structure.
        let out = format_local_now("yyyy-MM-dd HH:mm:ss");
        assert_eq!(out.len(), 19);
        assert_eq!(&out[4..5], "-");
        assert_eq!(&out[7..8], "-");
        assert_eq!(&out[10..11], " ");
        assert_eq!(&out[13..14], ":");
        assert_eq!(&out[16..17], ":");

        let out = format_local_now("MM/dd/yyyy hh:mm:ss tt");
        assert!(out.contains('/'));
        assert!(out.ends_with("AM") || out.ends_with("PM"));

        // A doubled quote is NOT an escaped quote: `'o''clock'` is the
        // two adjacent quoted literals "o" and "clock".
        let out = format_local_now("'lit' HH 'o''clock'");
        assert!(out.contains("lit"));
        assert!(out.contains("oclock"), "{out:?}");
        assert!(!out.contains("o'clock"), "{out:?}");

        let out = format_local_now("dd MMM yyyy");
        assert!(out.len() > 6);

        // Letters that are not reserved specifiers are copied to the
        // result unchanged, so the common ISO-style pattern with an
        // unquoted 'T'/'Z' and literal zone abbreviations work.
        let out = format_local_now("yyyy-MM-ddTHH:mm:ssZ");
        assert_eq!(out.len(), 20, "{out:?}");
        assert_eq!(&out[10..11], "T");
        assert!(out.ends_with('Z'), "{out:?}");
        assert!(format_local_now("HH:mm PST").ends_with(" PST"));
        let out = format_local_now("YYYY-MM-DD");
        assert!(out.starts_with("YYYY-") && out.ends_with("-DD"), "{out:?}");
        assert_eq!(out.len(), 10, "{out:?}");
    }

    #[test]
    fn dotnet_date_format_edge_specifiers() {
        // A lone 't' is the .NET STANDARD short-time specifier (see
        // dotnet_standard_format tests); inside a multi-char custom
        // format a 't' run of length 1 is still "A"/"P" and 'tt'+ is the
        // full designator.
        let t1 = format_local_now(" t");
        assert!(t1 == " A" || t1 == " P", "{t1:?}");
        let tt = format_local_now("tt");
        assert!(tt == "AM" || tt == "PM");
        // Single-char standard specifiers produce the standard patterns.
        let short_time = format_local_now("t");
        assert!(short_time.contains(':'), "{short_time:?}");
        assert!(short_time.ends_with("AM") || short_time.ends_with("PM"));
        let short_date = format_local_now("d");
        assert_eq!(short_date.matches('/').count(), 2, "{short_date:?}");
        // "" is the "G" general date/time pattern.
        let general = format_local_now("");
        assert!(general.contains('/'), "{general:?}");
        // 'f' run length = digit count (1..=7); 8+ is a .NET
        // FormatException, surfaced through playback's catch_unwind.
        let frac = format_local_now("fff");
        assert_eq!(frac.len(), 3);
        assert!(std::panic::catch_unwind(|| format_local_now("ffffffff")).is_err());
        // A lone 'z' is not a standard specifier -> FormatException;
        // "%z" forces the custom specifier. 'z'/'zz' show offset hours
        // only (no minute component, even for half-hour offsets).
        assert!(std::panic::catch_unwind(|| format_local_now("z")).is_err());
        let z = format_local_now("%z");
        assert!(z.starts_with('+') || z.starts_with('-'), "{z:?}");
        assert!(!z.contains(':'), "'z' is hours only: {z:?}");
        let z2 = format_local_now("zz");
        assert_eq!(z2.len(), 3, "'zz' is sign + padded hours: {z2:?}");
        // Lowercase 'k' is not a specifier at all: copied literally.
        assert_eq!(format_local_now("HH k").len(), 4);
        assert!(format_local_now("HH k").ends_with(" k"));
        assert_eq!(format_local_now("kk"), "kk");
        // 'y'/'yy' = two-digit year, 'yyy'+ = full.
        assert_eq!(format_local_now("yy").len(), 2);
        assert!(format_local_now("yyy").len() >= 3);
        // 'F' trims trailing zeros of the fraction; when nothing is
        // emitted the preceding decimal point is removed too.
        let f = format_local_now(".F");
        assert!(
            f.is_empty() || (f.len() == 2 && f[1..].chars().all(|c| c.is_ascii_digit())),
            "{f:?}"
        );
        // Extra repeats past the longest named form keep that form:
        // 'MMMMM' is the full month name, 'ddddd' the full weekday.
        let m5 = format_local_now("MMMMM");
        assert!(
            m5.len() >= 3 && m5.chars().all(|c| c.is_ascii_alphabetic()),
            "{m5:?}"
        );
        let d5 = format_local_now("ddddd");
        assert!(
            d5.len() >= 6 && d5.chars().all(|c| c.is_ascii_alphabetic()),
            "{d5:?}"
        );
        // Non-reserved letters ('e', 'w', 'q'…) are literal text.
        assert!(format_local_now("HH e").ends_with(" e"));
    }

    // ---------- RandomizeCoordinatesBy extremes ----------

    fn mouse_at(x: i32, y: i32, randomize: i32) -> MouseCommand {
        MouseCommand {
            mouse_x: x,
            mouse_y: y,
            mouse_event_code: MouseEventCodes::Move,
            use_current_position_ignore_xy: false,
            coordinates_mode: CoordinatesMode::Absolute,
            randomize_coordinates_by: randomize,
            ..Default::default()
        }
    }

    #[test]
    fn randomize_coordinates_by_i32_min_wraps_without_panic() {
        // `r.Next(n*2) - n` with n = int.MinValue: `n*2` wraps to 0,
        // `Next(0)` returns 0, and `0 - n` wraps to int.MinValue — the
        // port replicates the wrap instead of panicking on the
        // negation/range.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = mouse_at(10, -20, i32::MIN);
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        assert_eq!(
            *host.cursor.lock().unwrap(),
            Some((
                10i32.wrapping_add(i32::MIN),
                (-20i32).wrapping_add(i32::MIN)
            ))
        );
    }

    #[test]
    fn randomize_coordinates_by_huge_panics_like_csharp() {
        // `r.Next(n * 2)`: for n >= 2^30 the unchecked `n*2` wraps
        // negative -> ArgumentOutOfRangeException -> command error. The
        // port panics; playback's catch_unwind shows the error dialog.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = mouse_at(0, 0, 1i32 << 30);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut m, 0, &commands, &host, &mut playback, &settings);
        }));
        let err = result.expect_err("n = 2^30 must panic like C# Next(n*2)");
        let msg = err
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| err.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(msg.contains("out of range"), "panic message: {msg}");
        // No cursor move happened before the panic.
        assert_eq!(*host.cursor.lock().unwrap(), None);
    }

    #[test]
    fn randomize_coordinates_by_normal_range() {
        // n in [1, 2^30): `r.Next(n*2) - n` is uniform in [-n, n-1];
        // base coords stay within that window of the result.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let (bx, by, n) = (1000i32, -500i32, 50i32);
        for _ in 0..20 {
            let mut m = mouse_at(bx, by, n);
            run(&mut m, 0, &commands, &host, &mut playback, &settings);
            let (x, y) = host.cursor.lock().unwrap().unwrap();
            assert!(
                (bx - n..bx + n).contains(&x),
                "x={x} outside [{}, {})",
                bx - n,
                bx + n
            );
            assert!(
                (by - n..by + n).contains(&y),
                "y={y} outside [{}, {})",
                by - n,
                by + n
            );
        }
    }

    #[test]
    fn randomize_coordinates_by_negative_wrapped_span_succeeds() {
        // `r.Next(n * 2) - n` with unchecked int math: for
        // n = -(2^30) - 1, `n*2` wraps to +2 (positive), `Next(2)`
        // succeeds, and the subtract/adds wrap — the command must NOT
        // panic. Only n <= -2^30 with a wrapped-NEGATIVE span (i.e.
        // n = -2^30 exactly, where `n*2` wraps to i32::MIN) throws.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = mouse_at(10, -20, -(1i32 << 30) - 1);
        run(&mut m, 0, &commands, &host, &mut playback, &settings);
        // rx in [0, 2): x = 10 + (rx - n) wrapping — a real cursor move
        // happened (not the panic path's no-move).
        assert!(host.cursor.lock().unwrap().is_some());
    }

    #[test]
    fn randomize_coordinates_by_negative_boundary_panics() {
        // n = -(2^30): `n * 2` wraps to i32::MIN < 0 -> C#
        // `Next(negative)` throws -> this implementation panics with the same
        // "out of range" message before any cursor move.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let mut m = mouse_at(0, 0, -(1i32 << 30));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut m, 0, &commands, &host, &mut playback, &settings);
        }));
        let err = result.expect_err("n = -2^30 must panic like C# Next(n*2)");
        let msg = err
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| err.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(msg.contains("out of range"), "panic message: {msg}");
        assert_eq!(*host.cursor.lock().unwrap(), None);
    }

    #[test]
    fn dotnet_date_format_tt_zz_run_length_bounds() {
        // Extra repeats keep the longest form instead of throwing:
        // 'ttt'+ is still the full AM/PM designator and 'zzz'+ is
        // still the signed hh:mm offset.
        for spec in ["tt", "ttt", "tttt"] {
            let out = format_local_now(spec);
            assert!(out == "AM" || out == "PM", "{spec:?} -> {out:?}");
        }
        for spec in ["zzz", "zzzz", "zzzzz"] {
            let out = format_local_now(spec);
            assert_eq!(out.len(), 6, "{spec:?} -> {out:?}");
            assert_eq!(&out[3..4], ":", "{spec:?} -> {out:?}");
        }
    }

    #[test]
    fn dotnet_date_format_hms_k_run_length_bounds() {
        // H/h/m/s: 1 repeat is unpadded, 2+ repeats are zero-padded
        // to two digits (extra repeats are ignored, not an error).
        for spec in ["HHH", "hhh", "mmm", "sss", "HHHH"] {
            let out = format_local_now(spec);
            assert_eq!(out.len(), 2, "{spec:?} -> {out:?}");
            assert!(
                out.chars().all(|c| c.is_ascii_digit()),
                "{spec:?} -> {out:?}"
            );
        }
        // 'K' consumes one character at a time, so "KK" emits the
        // offset twice; a lone 'K' is not a standard specifier.
        let kk = format_local_now("KK");
        assert_eq!(kk.len(), 12, "{kk:?}");
        assert_eq!(&kk[..6], &kk[6..], "{kk:?}");
        assert!(std::panic::catch_unwind(|| format_local_now("K")).is_err());
        let k = format_local_now("%K");
        assert_eq!(k.len(), 6, "{k:?}");
        assert_eq!(&k[3..4], ":", "{k:?}");
    }

    #[test]
    fn dotnet_date_format_single_char_must_be_standard() {
        // Any single-character format that is not a standard
        // specifier is a FormatException, even when the character
        // would be a valid custom specifier or a literal in a longer
        // format ("H", "-", " ", "é"); "%H" / " H" force custom.
        for bad in ["H", "h", "k", "K", "z", "-", " ", "5", "é", "q"] {
            assert!(
                std::panic::catch_unwind(|| format_local_now(bad)).is_err(),
                "{bad:?} must be a FormatException"
            );
        }
        assert!(format_local_now("%H").chars().all(|c| c.is_ascii_digit()));
        assert_eq!(format_local_now("-HH").len(), 3);
        // A single astral character is two UTF-16 code units, so it
        // is a custom format (a literal), not a standard specifier.
        assert_eq!(format_local_now("😀"), "😀");
    }

    #[test]
    fn dotnet_date_format_era_specifiers() {
        // .NET 'g' with any number of repeats is the era name; the
        // Gregorian calendar gives "A.D.".
        // (A lone 'g' is the standard general-date specifier, so use
        // multi-char formats to reach the custom specifier path.)
        assert_eq!(format_local_now("'x' g"), "x A.D.");
        assert_eq!(format_local_now("gg"), "A.D.");
        assert_eq!(format_local_now("ggg"), "A.D.");
        assert_eq!(format_local_now("gggg"), "A.D.");
        // 'G' is not a custom specifier, so it is literal text in a
        // multi-char format (a lone 'G' is the standard general
        // date/time pattern and stays valid).
        assert_eq!(format_local_now("GG"), "GG");
        assert_eq!(format_local_now("gG"), "A.D.G");
        assert!(matches!(
            std::panic::catch_unwind(|| format_local_now("G")),
            Ok(_)
        ));
    }

    #[test]
    fn dotnet_date_format_percent_and_backslash_escapes() {
        // .NET custom formats: `%x` forces the single-character custom
        // specifier `x` (so "%d" is the day-of-month, not the standard
        // short-date pattern and not a literal '%'), and `\x` is the
        // literal character `x`.
        let day = format_local_now("%d");
        let day_num: u32 = day.parse().expect("%d is a bare day number");
        assert!((1..=31).contains(&day_num), "{day:?}");
        assert_eq!(day, day_num.to_string(), "%d must be unpadded");
        // "%M" is the bare month number, where a lone "M" would be the
        // standard month/day pattern.
        let month: u32 = format_local_now("%M").parse().expect("%M month");
        assert!((1..=12).contains(&month));
        // "%x" where x is not a specifier copies x literally, and
        // the separator specifiers work through '%' too.
        assert_eq!(format_local_now("%q"), "q");
        assert_eq!(format_local_now("%k"), "k");
        assert_eq!(format_local_now("%5"), "5");
        assert_eq!(format_local_now("%:"), ":");
        assert_eq!(format_local_now("%/"), "/");
        // Backslash-escaped letters are literals, not specifiers.
        assert_eq!(format_local_now(r"\d\M\y"), "dMy");
        assert_eq!(format_local_now(r"HH\:mm").len(), 5);
        assert_eq!(format_local_now(r"\\"), "\\");
        // Empty quoted literals are valid and emit nothing; a
        // backslash inside a quoted literal escapes the next char
        // (including the quote itself).
        assert_eq!(format_local_now("''"), "");
        assert_eq!(format_local_now("\"\""), "");
        assert_eq!(format_local_now("''HH").len(), 2);
        assert!(format_local_now(r"'a\'b' HH").starts_with("a'b "));
        // A dangling '%'/'\', "%%", or an unterminated quoted literal
        // is a .NET FormatException, not silently-typed text.
        for bad in [
            "%", "HH %", "%%", "%'", "%\"", "%\\", "\\", "HH \\", "'abc", "\"abc", "yyyy '",
        ] {
            assert!(
                std::panic::catch_unwind(|| format_local_now(bad)).is_err(),
                "{bad:?} must be a FormatException"
            );
        }
    }

    #[test]
    fn dotnet_date_format_year_run_padding() {
        // .NET: 'y' in a custom format is the unpadded two-digit year,
        // 'yy' zero-padded, and 'yyy'+ pads the full year to at least
        // that many digits ('yyyyy' -> five digits).
        let y = format_local_now("y-");
        let yy = format_local_now("yy-");
        assert_eq!(
            y.trim_end_matches('-').parse::<u32>().unwrap(),
            yy.trim_end_matches('-').parse::<u32>().unwrap()
        );
        assert_eq!(format_local_now("yyyyy").len(), 5);
        assert_eq!(format_local_now("yyyyyy").len(), 6);
        assert!(format_local_now("yyyyy").starts_with('0'));
    }

    #[test]
    fn dotnet_date_format_empty_fraction_removes_decimal_point() {
        // "ss.FFF" at a zero fraction emits no dot: the 'F' specifier
        // removes a '.' immediately before it when it emits nothing.
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 18, 8, 0, 0)
            .single()
            .expect("unambiguous local time");
        let out = expand_format_sentinels("05.\u{E000}F3\u{E000}", &now, '\u{E000}');
        assert_eq!(out, "05");
        // 'z'/'zz' drop the minute component of a half-hour offset.
        assert_eq!(dotnet_offset_hours(5 * 3600 + 1800, false), "+5");
        assert_eq!(dotnet_offset_hours(5 * 3600 + 1800, true), "+05");
        assert_eq!(dotnet_offset_hours(-(3 * 3600 + 1800), false), "-3");
        assert_eq!(dotnet_offset_hours(-1800, true), "-00");
        // A literal private-use character in the format must survive
        // untouched instead of being read as an internal marker.
        assert_eq!(
            format_local_now("'\u{E000}f1\u{E000}'"),
            "\u{E000}f1\u{E000}"
        );
    }

    #[test]
    fn dotnet_date_format_all_bmp_private_use_literals_survive() {
        // A format that happens to contain every BMP private-use
        // character must still not have its literal text mistaken
        // for an internal marker: the literal
        // `U+E000 f1 U+E000` sequence stays verbatim and only the
        // real `f` specifier expands to a fraction digit.
        let mut format: String = ('\u{E000}'..='\u{F8FF}').collect();
        format.push_str("'\u{E000}f1\u{E000}' f");
        let out = format_local_now(&format);
        let mut expected: String = ('\u{E000}'..='\u{F8FF}').collect();
        expected.push_str("\u{E000}f1\u{E000} ");
        assert_eq!(out.len(), expected.len() + 1, "output tail {out:?}");
        assert!(out.starts_with(&expected), "literal PUA text changed");
        assert!(out.ends_with(|c: char| c.is_ascii_digit()), "{out:?}");
    }

    #[test]
    fn dotnet_date_format_many_fraction_and_year_tokens_expand() {
        // Many sentinel-backed tokens in one format all expand (and
        // an empty `F` still drops its dot) — the expansion is a
        // single pass, so a long pasted format cannot stall
        // playback quadratically.
        let format = "ss.FFF yyyy ".repeat(2_000);
        let out = format_local_now(&format);
        assert!(!out.contains('\u{E000}'), "marker leaked into output");
        let fields: Vec<&str> = out.split(' ').filter(|f| !f.is_empty()).collect();
        assert_eq!(fields.len(), 4_000, "{out:.80}");
        assert!(
            fields
                .iter()
                .skip(1)
                .step_by(2)
                .all(|y| y.len() == 4 && y.chars().all(|c| c.is_ascii_digit())),
            "{out:.80}"
        );
    }

    #[test]
    fn date_format_adjacent_tokens_and_quoted_specifiers() {
        // Adjacent specifier runs with no separator between them each
        // expand in place: "HHmmss" is three two-digit fields back to
        // back, and an eight-long year run pads to eight digits.
        let out = format_local_now("HHmmss");
        assert_eq!(out.len(), 6, "{out:?}");
        assert!(out.chars().all(|c| c.is_ascii_digit()), "{out:?}");
        assert!(out[..2].parse::<u32>().unwrap() <= 23, "{out:?}");
        assert!(out[2..4].parse::<u32>().unwrap() <= 59, "{out:?}");
        assert!(out[4..].parse::<u32>().unwrap() <= 60, "{out:?}");
        let out = format_local_now("yyyyyyyy");
        assert_eq!(out.len(), 8, "{out:?}");
        assert!(out.starts_with("0000"), "{out:?}");

        // Specifier letters inside quotes are literal text, so a
        // quoted pattern next to the real one types both spellings;
        // adjacent quoted literals (either quote kind, empty pairs
        // included) concatenate with nothing between them.
        let out = format_local_now("'yyyy-MM-dd' yyyy");
        assert!(out.starts_with("yyyy-MM-dd "), "{out:?}");
        assert_eq!(out.len(), "yyyy-MM-dd ".len() + 4, "{out:?}");
        let out = format_local_now("\"HH:mm\" HH");
        assert!(out.starts_with("HH:mm "), "{out:?}");
        assert_eq!(out.len(), "HH:mm ".len() + 2, "{out:?}");
        assert_eq!(format_local_now("'a'\"b\"'c'"), "abc");
        let out = format_local_now("HH''mm");
        assert_eq!(out.len(), 4, "{out:?}");
        assert!(out.chars().all(|c| c.is_ascii_digit()), "{out:?}");

        // Escaped specifier letters stay literal even directly
        // beside the real specifier, and "%x" forms chain: each
        // forces its single-character specifier in turn.
        let out = format_local_now(r"\H\H HH");
        assert!(out.starts_with("HH "), "{out:?}");
        assert_eq!(out.len(), 5, "{out:?}");
        let out = format_local_now("%d-%M-%y");
        let parts: Vec<&str> = out.split('-').collect();
        assert_eq!(parts.len(), 3, "{out:?}");
        let day: u32 = parts[0].parse().expect("day number");
        let month: u32 = parts[1].parse().expect("month number");
        let year: u32 = parts[2].parse().expect("two-digit year");
        assert!((1..=31).contains(&day), "{out:?}");
        assert!((1..=12).contains(&month), "{out:?}");
        assert!(year <= 99, "{out:?}");
        // A quoted run of fraction letters is literal, not an
        // over-long fraction specifier.
        assert_eq!(format_local_now("'ffffffff'"), "ffffffff");
    }

    #[test]
    fn type_text_special_key_syntax_and_unicode_paste_verbatim() {
        // TYPE TEXT has no special-key syntax: brace/modifier
        // spellings, tab, CRLF and astral emoji are pasted exactly
        // as authored, never interpreted as keystrokes.
        let commands = Vec::new();
        let host = mock_host();
        let mut playback = mock_playback();
        let settings = Settings::default();
        let text = "{ENTER} {F1} +^%~\tline1\r\n\u{1F600} e\u{301}";
        let mut t = TypeTextCommand {
            text: text.to_string(),
        };
        run(&mut t, 0, &commands, &host, &mut playback, &settings);
        assert!(
            host.events
                .lock()
                .unwrap()
                .contains(&format!("clip:set:{text}")),
            "events {:?}",
            host.events.lock().unwrap()
        );
    }
}
