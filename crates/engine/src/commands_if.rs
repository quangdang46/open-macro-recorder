//! IF-family commands — ports of the `IfMacroCommand` subclasses from
//! the specification and the specification (`IfClipboardCommand`) plus the
//! screen IFs from the specification (`IfPixelFoundCommand`,
//! `IfImageCommand`). Every command shares the same process protocol:
//! evaluate the condition; when false, jump to the matching ELSE or ENDIF
//! via `commands::flow::skip_to_else_or_endif` (depth-counted, lands ON the
//! boundary index so the engine's `+1` runs the else-branch or exits).
//!
//! Screen scanning delegates to `crate::screen_match` (the FindPixel /
//! FindImage helper ports).

use std::path::Path;

use crate::command::{
    escape_text, escape_text_last_field, escape_text_middle_field, escape_title_middle_field,
    fold_case_simple, like, middle_field_needs_sacrificial_tail, raw_last_field,
    window_caption_is_blank, CommandContext, CommandKind, MacroCommand,
};
use crate::commands::flow::skip_to_else_or_endif;
use crate::commands_wait::wait_process_name_is_blank;
use crate::dotnet_regex::{compile_user_regex, fancy_is_match_warned, UserRegex};
use crate::primitives::{ClipboardCompareType, Rect};
use crate::screen_match::{
    capture_with_cursor_park_located, capture_with_cursor_park_located_stoppable,
    decode_needle_cached, decode_needle_cached_stoppable, established_screen_bounds,
    established_screen_bounds_stoppable, find_pixel, find_pixel_stoppable, get_bitmap_as_base64,
    get_pixel_color, get_pixel_color_stoppable, is_decodable_image, search_bitmap_in_capture,
    set_cursor_to_match,
};

/// Shared `IfMacroCommand.ProcessCommand`: `None` (continue) when the
/// condition holds, otherwise the absolute index of the matching
/// ELSE/ENDIF — the engine adds 1, so an ELSE index resumes inside the
/// else-branch and an ENDIF index resumes after the block.
fn if_process(ok: bool, ctx: &mut CommandContext) -> Option<usize> {
    if ok {
        None
    } else {
        Some(skip_to_else_or_endif(ctx))
    }
}

fn flag(b: bool) -> &'static str {
    if b {
        "1"
    } else {
        "0"
    }
}

// ---------- IF MESSAGE ----------

/// `IfMessageCommand`.
pub struct IfMessageCommand {
    pub message_text: String,
}

impl MacroCommand for IfMessageCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like MESSAGE BOX / SET CLIPBOARD: a stop
        // landing after the worker's boundary check must not pop a
        // blocking Yes/No dialog the user then has to dismiss before
        // the abort takes effect.
        if ctx.playback.is_stopped() {
            return None;
        }
        let ok = ctx.playback.confirm_yes_no(&self.message_text);
        if ctx.playback.is_stopped() {
            // Stopped while the dialog was open: no branch jump, the
            // playback boundary finishes the run (the same rule the
            // screen IF commands apply after a blocking evaluation).
            // Applying the jump would also move the reported
            // last-played position into a branch that never ran.
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF MESSAGE"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF MESSAGE".to_string(), self.message_text.clone()]
    }
    fn to_line(&self) -> String {
        format!(
            "IF MESSAGE : {}",
            escape_text_last_field(&self.message_text)
        )
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfMessageForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IfMessage(
            crate::command::IfMessageDialogFields {
                message_text: self.message_text.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IfMessage(f) = fields {
            self.message_text = f.message_text.clone();
        }
    }
}

// ---------- IF FILE EXISTS ----------

/// `IfFileExistsCommand`.
pub struct IfFileExistsCommand {
    pub filename: String,
}

/// Anchored, case-insensitive `*`/`?` match — equivalent to the
/// `Directory.GetFiles(dir, pattern)` name filter (top-level files only).
///
/// The filter behind that API uses Win32/DOS wildcard semantics, not
/// Unix glob: every `?` is a DOS_QM (one character, collapsing to
/// zero just before a `.` or at the end of the name, so
/// `report?.csv` matches `report.csv`), a `.` before `?`/`*` is a
/// DOS_DOT (a literal dot or the end of the name, so `foo.*` and
/// `foo.???` match the extensionless `foo`), and a trailing `*.`
/// is a DOS_STAR (`*.` matches only names without an extension).
/// `"*.*"` matches everything, extensionless files included.
/// Only `*` and `?` are special: character classes are not part of
/// this filter, so `[...]` matches those brackets literally.
/// Matching runs over UTF-16 units with simple (1:1) case folding,
/// like the underlying name filter: a `?` spans exactly one unit
/// (an astral character needs two), and a character with no simple
/// fold (U+0130) stays one unit instead of expanding the way full
/// lowercasing would, which made `?.txt` miss a one-character name
/// spelled with it and let its spelling match a two-character name.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Tok {
        Lit(u16),
        Star,
        /// Trailing `*.`: the rest of the name, provided it carries
        /// no extension dot (a final dot is consumed).
        DosStar,
        DosQm,
        DosDot,
    }

    let p: Vec<u16> = fold_case_simple(pattern).encode_utf16().collect();
    let n: Vec<u16> = fold_case_simple(name).encode_utf16().collect();
    let nn = n.len();
    let (qm, star, dot) = (u16::from(b'?'), u16::from(b'*'), u16::from(b'.'));
    // Tokenise with the redundancies a long pattern can carry
    // collapsed away. The pattern is one macro line and can be
    // orders of magnitude longer than any file name, and this
    // matcher runs once per directory entry: a million `*` (or
    // `?`, or literals) must not cost a million-row table per
    // entry (see the DP below). A run of `*` is one `*`. A run
    // of DOS_QM longer than the name is capped at `nn + 1`: from
    // any position such a run can only end after consuming the
    // whole non-dot run ahead of it (the rest collapse at the
    // dot/end), which `nn + 1` already reaches, so longer runs
    // reach exactly the same positions. Every literal consumes
    // one unit, so more literals than the name has units can
    // never match.
    let mut toks: Vec<Tok> = Vec::new();
    let mut qm_run = 0usize;
    let mut lit_count = 0usize;
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            c if c == qm => {
                if qm_run <= nn {
                    toks.push(Tok::DosQm);
                    qm_run += 1;
                }
            }
            c if c == star && i + 2 == p.len() && p[i + 1] == dot => {
                toks.push(Tok::DosStar);
                qm_run = 0;
                i += 1;
            }
            c if c == star => {
                if toks.last() != Some(&Tok::Star) {
                    toks.push(Tok::Star);
                }
                qm_run = 0;
            }
            c if c == dot && matches!(p.get(i + 1), Some(&next) if next == qm || next == star) => {
                toks.push(Tok::DosDot);
                qm_run = 0;
            }
            // Path normalisation eats one trailing period:
            // `foo?.` filters like `foo?`.
            c if c == dot && i + 1 == p.len() && i > 0 && p[i - 1] != dot => {}
            c => {
                lit_count += 1;
                if lit_count > nn {
                    return false;
                }
                toks.push(Tok::Lit(c));
                qm_run = 0;
            }
        }
        i += 1;
    }

    // DP over (token, name) suffixes, one bitset row at a time:
    // bit `ni` of a row is "the tokens from here match the name
    // from `ni`". Each token transition is a few word operations
    // over the row (a real entry name is a handful of words), so
    // the work is linear in the token count with a small
    // constant and the memory is O(name) — the full
    // `(tokens + 1) x (name + 1)` table this replaced hung /
    // OOM-aborted playback on a long pattern (the stop flag is
    // only checked between commands), once per directory entry.
    let words = (nn + 64) / 64;
    let set_bit = |row: &mut [u64], ni: usize| row[ni / 64] |= 1u64 << (ni % 64);
    let mut dot_mask = vec![0u64; words];
    let mut nondot_mask = vec![0u64; words];
    for (ni, &unit) in n.iter().enumerate() {
        if unit == dot {
            set_bit(&mut dot_mask, ni);
        } else {
            set_bit(&mut nondot_mask, ni);
        }
    }
    // DOS_STAR positions: no extension dot in the rest of the
    // name, one final dot consumed (`archive.tar.` still has
    // its extension dot). That is every position past the last
    // dot before the optional final one.
    let mut dosstar_mask = vec![0u64; words];
    {
        let end = if nn > 0 && n[nn - 1] == dot { nn - 1 } else { nn };
        let last_dot = (0..end).rev().find(|&ni| n[ni] == dot);
        for ni in last_dot.map_or(0, |d| d + 1)..=nn {
            set_bit(&mut dosstar_mask, ni);
        }
    }
    // Row for the empty token suffix: only the empty name suffix
    // matches.
    let mut next = vec![0u64; words];
    set_bit(&mut next, nn);
    let mut cur = vec![0u64; words];
    let mut shifted = vec![0u64; words];
    let mut lit_mask = vec![0u64; words];
    for tok in toks.iter().rev() {
        // `shifted[ni] = next[ni + 1]`, the row after consuming
        // one unit.
        for w in 0..words {
            shifted[w] = next[w] >> 1;
            if w + 1 < words {
                shifted[w] |= (next[w + 1] & 1) << 63;
            }
        }
        match *tok {
            Tok::Lit(c) => {
                // At most `nn` literals reach here (see the
                // tokeniser), so building this mask per literal
                // stays bounded by the name length squared.
                lit_mask.iter_mut().for_each(|w| *w = 0);
                for (ni, &unit) in n.iter().enumerate() {
                    if unit == c {
                        set_bit(&mut lit_mask, ni);
                    }
                }
                for w in 0..words {
                    cur[w] = shifted[w] & lit_mask[w];
                }
            }
            // `cur[ni] = next[ni] || cur[ni + 1]`: every position
            // up to the highest set bit of `next`.
            Tok::Star => {
                let highest = (0..words).rev().find_map(|w| {
                    (next[w] != 0).then(|| w * 64 + 63 - next[w].leading_zeros() as usize)
                });
                cur.iter_mut().for_each(|w| *w = 0);
                if let Some(h) = highest {
                    for w in 0..h / 64 {
                        cur[w] = u64::MAX;
                    }
                    cur[h / 64] = if h % 64 == 63 {
                        u64::MAX
                    } else {
                        (1u64 << (h % 64 + 1)) - 1
                    };
                }
            }
            Tok::DosStar => {
                if next[nn / 64] >> (nn % 64) & 1 == 1 {
                    cur.copy_from_slice(&dosstar_mask);
                } else {
                    cur.iter_mut().for_each(|w| *w = 0);
                }
            }
            Tok::DosQm => {
                for w in 0..words {
                    // Collapse at a dot / the end (`next[ni]`), or
                    // consume one non-dot unit (`next[ni + 1]`).
                    let collapse = next[w] & dot_mask[w];
                    let consume = shifted[w] & nondot_mask[w];
                    cur[w] = collapse | consume;
                }
                // The end position collapses too; it is in
                // neither mask (both cover `ni < nn` only).
                if next[nn / 64] >> (nn % 64) & 1 == 1 {
                    set_bit(&mut cur, nn);
                }
            }
            Tok::DosDot => {
                for w in 0..words {
                    cur[w] = shifted[w] & dot_mask[w];
                }
                // Or match empty at the end of the name.
                if next[nn / 64] >> (nn % 64) & 1 == 1 {
                    set_bit(&mut cur, nn);
                }
            }
        }
        std::mem::swap(&mut next, &mut cur);
    }
    next[0] & 1 == 1
}

impl IfFileExistsCommand {
    /// `Err` where the specified `Directory.GetFiles` throws (empty
    /// directory part, missing/unreadable directory).
    fn evaluate_result(&self) -> Result<bool, String> {
        self.evaluate_result_stoppable(&|| false)
    }

    /// Playback variant of [`Self::evaluate_result`]: a stop
    /// landing during the wildcard directory scan abandons the
    /// scan at the next entry instead of enumerating (and
    /// stat'ing matching entries in) the whole directory first —
    /// on a huge or slow directory the stop hotkey otherwise
    /// appeared dead until the scan finished, and the entry
    /// check in `process` cannot help once the scan has
    /// started. Abandoning returns `Ok(false)` with no verdict:
    /// `process` re-checks the stop flag before reporting an
    /// error or applying the branch jump, so neither happens.
    /// The plain-path branch is a single stat and needs no
    /// poll. The edit dialog's Test button keeps the
    /// unstoppable form above.
    fn evaluate_result_stoppable(&self, is_stopped: &dyn Fn() -> bool) -> Result<bool, String> {
        // No filesystem allows a NUL in a file name. A plain
        // path carrying one already errors through the stat
        // below, but a wildcard pattern carrying one in its
        // name part (`dir\*\0.txt`) matched nothing and
        // silently took the ELSE branch; report it like the
        // other unevaluatable shapes instead. The edit dialog
        // refuses a NUL up front — this guards hand-edited
        // files.
        if self.filename.contains('\0') {
            return Err(
                "The path contains a NUL character, which no file name can contain.".to_string(),
            );
        }
        // A quoted/padded pattern (`"dir\\*.txt"`) unwraps before
        // the directory/name split below, which would otherwise
        // keep the quotes in both halves and never match; a literal
        // entry of the quoted spelling still wins.
        let filename = if std::fs::symlink_metadata(&self.filename).is_ok() {
            std::borrow::Cow::Borrowed(self.filename.as_str())
        } else {
            crate::macro_path::unquote_pasted_path(&self.filename)
        };
        let filename: &str = &filename;
        if filename.contains('*') || filename.contains('?') {
            // Path.GetDirectoryName/GetFileName split on both separators so
            // Windows-style paths behave like the specified on any host OS.
            // Keep the separator: `Path.GetDirectoryName("C:\\*.txt")`
            // returns `"C:\\"` (the root), not `"C:"` (drive-relative).
            let (dir, name) = match filename.rfind(['/', '\\']) {
                Some(i) => (&filename[..=i], &filename[i + 1..]),
                None => ("", filename),
            };
            // `Path.GetDirectoryName("*.txt")` returns `""` (NOT null),
            // so the cross-platform design `dir ?? "."` does NOT substitute and
            // `Directory.GetFiles("", …)` throws ArgumentException —
            // crash in the specified behaviour. Playback reports the error and
            // takes the ELSE branch (see `process`); a bare wildcard must
            // NOT silently scan ".".
            if dir.is_empty() {
                // Name the pattern: the playback error dialog shows
                // only the command name plus this message, so an
                // unnamed error cannot be tied to the command that
                // failed in a macro with several such checks. The
                // same naming applies to every error below.
                return Err(format!(
                    "{filename}: the pattern has no directory part to scan"
                ));
            }
            // `Path.GetDirectoryName` keeps the separator (`C:\*.txt` ->
            // `C:\`), but on Unix a `\` inside an otherwise-/ path is a
            // literal char — trim the trailing separator unless `dir` is
            // a filesystem root (`/`, `\`, `X:\`).
            let trimmed = dir.trim_end_matches(['/', '\\']);
            let dir_fs = if trimmed.is_empty() || trimmed.ends_with(':') {
                dir
            } else {
                trimmed
            };
            // `Directory.GetFiles` throws for a missing/unreadable dir —
            // same error path as the empty-dir case above. The
            // directory part may still contain inner `\` separators
            // (`sub\deep\*.txt`); resolve the Windows spelling like
            // the plain branch below.
            let dir_resolved = crate::macro_path::resolve_existing(dir_fs);
            let entries =
                std::fs::read_dir(dir_resolved.as_ref()).map_err(|e| format!("{filename}: {e}"))?;
            // A matching entry that cannot be stat'ed for a reason
            // other than "its target is not there" (a symlink loop,
            // a readable-but-not-searchable directory) must not fold
            // into `false` via `is_file`: the plain branch below
            // surfaces the same failure, so the wildcard spelling of
            // the same check silently taking the ELSE branch was the
            // odd one out. Keep scanning after such an entry — a
            // later matching entry still proves existence —
            // and only report the error when nothing matched. A
            // dangling symlink (NotFound/NotADirectory) and a
            // matching directory stay `false`, and entries whose
            // names do not match are never stat'ed, so an unrelated
            // broken entry cannot fail the check. An enumeration
            // error likewise surfaces instead of truncating the scan
            // into a silent `false`.
            let mut unstatable: Option<String> = None;
            for entry in entries {
                // Stop landed during the scan: abandon it (see
                // `evaluate_result_stoppable`) instead of
                // enumerating the rest of the directory, and do
                // not surface an enumeration error for the abort
                // the user asked for.
                if is_stopped() {
                    return Ok(false);
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) if is_stopped() => return Ok(false),
                    Err(e) => return Err(format!("{filename}: {e}")),
                };
                if !wildcard_match(name, &entry.file_name().to_string_lossy()) {
                    continue;
                }
                match std::fs::metadata(entry.path()) {
                    // Existence, not regularity: a matching socket /
                    // FIFO / device entry counts, like the plain
                    // branch below; only a directory does not.
                    Ok(md) if !md.is_dir() => return Ok(true),
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) => {}
                    Err(e) => {
                        unstatable
                            .get_or_insert_with(|| format!("{}: {e}", entry.path().display()));
                    }
                }
            }
            return match unstatable {
                Some(e) => Err(e),
                None => Ok(false),
            };
        }
        let resolved = crate::macro_path::resolve_existing(&self.filename);
        // Only a genuinely missing entry is `false`: `is_file`
        // folded every other stat failure (an unsearchable parent
        // directory, a symlink loop in a parent component, an
        // over-long name) into the missing case, so playback
        // silently took the ELSE branch as if the file were absent
        // — while the wildcard branch above and COPY/DELETE FILE
        // surface the same failures. A directory or a dangling
        // symlink stays `false` (metadata follows the link, so a
        // dangling one is NotFound).
        match std::fs::metadata(resolved.as_ref()) {
            // Existence, not regularity: a socket / FIFO / device
            // entry a macro waits on exists even though it is not a
            // regular file; only a directory is `false`.
            Ok(md) => Ok(!md.is_dir()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(format!("{resolved}: {e}")),
        }
    }

    fn evaluate(&self) -> bool {
        self.evaluate_result().unwrap_or_else(|e| panic!("{e}"))
    }
}

impl MacroCommand for IfFileExistsCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like IF MESSAGE / IF CLIPBOARD: a stop
        // landing after the worker's boundary check must not still
        // stat/enumerate (a wildcard scan of a slow directory can
        // block), pop the error dialog below, or apply the branch
        // jump into a branch that never ran.
        if ctx.playback.is_stopped() {
            return None;
        }
        // An unevaluatable condition (bare wildcard, missing directory)
        // must not panic into the engine's catch_unwind: that continues
        // at the next command, inside the IF body as if the condition
        // were true. Report the error and take the ELSE branch, like
        // IF ITERATION MOD 0.
        let ok = match self.evaluate_result_stoppable(&|| ctx.playback.is_stopped()) {
            Ok(ok) => ok,
            Err(e) => {
                if !ctx.playback.is_stopped() {
                    ctx.playback.show_message(&format!(
                        "Error executing command '{}':\n{e}",
                        self.command_name()
                    ));
                }
                false
            }
        };
        if ctx.playback.is_stopped() {
            // Stopped during the evaluation or the error dialog: no
            // branch jump, the playback boundary finishes the run.
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF FILE EXISTS"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF FILE EXISTS".to_string(), self.filename.clone()]
    }
    fn to_line(&self) -> String {
        format!("IF FILE EXISTS : {}", raw_last_field(&self.filename))
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfFileExistsForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::FilePath(
            crate::command::FilePathDialogFields {
                filename: self.filename.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::FilePath(f) = fields {
            self.filename = f.filename.clone();
        }
    }
}

// ---------- IF CLIPBOARD EQUALS ----------

/// `IfClipboardCommand`. `contains` is kept for parser fidelity — the specified
/// `EvaluateCondition` reads only `CompareType` (the file format derives
/// CompareType from field 3, making the Contains flag redundant).
pub struct IfClipboardCommand {
    pub compared_text: String,
    pub contains: bool,
    pub not_equals: bool,
    pub compare_type: ClipboardCompareType,
}

impl MacroCommand for IfClipboardCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like IF MESSAGE / SET CLIPBOARD: a stop
        // landing after the worker's boundary check must not still
        // read the clipboard (a portal read can block, and an
        // oversize one queues a warning dialog) or apply the branch
        // jump, which would move the reported last-played position
        // into a branch that never ran.
        if ctx.playback.is_stopped() {
            return None;
        }
        // Same condition as `eval_condition` (the edit-dialog `btnTest`
        // path) — both reduce to `flag != NOTEquals` — but through
        // the stoppable read, so a stop landing mid-read also
        // suppresses the read's warning, not just the jump below.
        let ok = self.eval_condition_stoppable(ctx.host, &*ctx.playback);
        if ctx.playback.is_stopped() {
            // Stopped while the read was in flight: no branch jump,
            // the playback boundary finishes the run (the same rule
            // IF MESSAGE and the screen IF commands apply after a
            // blocking evaluation).
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF CLIPBOARD EQUALS"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF CLIPBOARD".to_string(), self.compared_text.clone()]
    }
    fn to_line(&self) -> String {
        let standard = escape_text(&self.compared_text);
        // Text ending in " :" with the default tail: sacrificial
        // form, or the canonical tail re-splits it on reload.
        if !self.not_equals
            && !self.contains
            && self.compare_type == ClipboardCompareType::Equals
            && middle_field_needs_sacrificial_tail(&standard)
            && crate::command::unescape_text(&standard) == self.compared_text
        {
            return format!("IF CLIPBOARD EQUALS : {standard} :");
        }
        let line = |text: &str| {
            format!(
                "IF CLIPBOARD EQUALS : {} : {} : {}",
                text,
                flag(self.not_equals),
                self.compare_type as i32
            )
        };
        // Overlapping separators ("a : : 1") survive the plain
        // chain as a raw " : " that re-splits on reload and
        // shifts the flag fields; pick an encoding of the same
        // text that parses back to these exact fields. The
        // parser derives `contains` from the compare type, so
        // that field is not part of the comparison.
        let text = escape_text_middle_field(&self.compared_text, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0].lock().unwrap_or_else(|e| e.into_inner()).edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::IfClip(f))
                            if f.compared_text == self.compared_text
                                && f.not_equals == self.not_equals
                                && f.compare_type == self.compare_type
                    )
            })
        });
        line(&text)
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfClipForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IfClip(
            crate::command::IfClipDialogFields {
                compared_text: self.compared_text.clone(),
                not_equals: self.not_equals,
                contains: self.contains,
                compare_type: self.compare_type,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IfClip(f) = fields {
            self.compared_text = f.compared_text.clone();
            self.not_equals = f.not_equals;
            self.contains = f.contains;
            self.compare_type = f.compare_type;
        }
    }
}

/// Warn why a window-title regex can never match. The backend
/// predicate itself stays silent-false for both cases (the specified
/// `catch { match = false }`), but a typo'd pattern otherwise looks
/// exactly like "window not open" forever. Branch behaviour is
/// unchanged. Returns whether the pattern is unmatchable (for
/// tests). Callers that poll (WAIT FOR WINDOW) must call this ONCE
/// before the loop, not per poll.
///
/// Playback callers pass their host: the warning queues for the GUI
/// (stderr alone is invisible there) deduplicated by pattern alone
/// — key and message alike carry no command name, so the same bad
/// pattern reaching IF/WAIT/CLOSE/SWITCH/MOVE WINDOW warns once in
/// total (the gate identity is key + message), while a second bad
/// pattern is not suppressed by the first. Edit-dialog
/// Test callers pass `None`: the user is already looking at the
/// dialog's result, so a queued warning dialog would stack on it —
/// they get the same once-per-pattern line on stderr instead
/// (capped, like the IF PROCESS EXISTS log, so endless distinct
/// patterns cannot grow the set without bound).
pub(crate) fn warn_unmatchable_window_regex(
    host: Option<&dyn crate::host::PlatformHost>,
    window_name: &str,
) -> bool {
    warn_window_regex(host, window_name, true)
}

/// Playback warning for CLOSE/SWITCH/MOVE WINDOW patterns using
/// .NET-only syntax no engine here can evaluate: the backends'
/// `find_window` used to log that to stderr on EVERY execution
/// (twice for MOVE's two enumeration passes; macOS not at all), so
/// a GUI user saw a silent no-op and a headless loop spammed. Queue
/// the same warn-once GUI warning as IF WINDOW instead. Only the
/// unsupported case: an invalid-in-both pattern keeps its existing
/// surface (the Windows/Linux backends panic into the playback
/// error dialog), so warning here too would double-report it.
pub(crate) fn warn_unsupported_window_regex(
    host: &dyn crate::host::PlatformHost,
    window_name: &str,
) -> bool {
    warn_window_regex(Some(host), window_name, false)
}

fn warn_window_regex(
    host: Option<&dyn crate::host::PlatformHost>,
    window_name: &str,
    include_invalid: bool,
) -> bool {
    // The message names the pattern, never the command: every
    // window command sharing this pattern must produce the
    // identical key + message or the warn-once gate (identity =
    // key + message) would dialog once per command.
    let msg = if let Some(what) = crate::dotnet_regex::unsupported_dotnet_syntax(window_name) {
        format!(
            "Window title pattern {window_name:?} uses .NET-only regex syntax ({what}); treating as no match (internal notes AC20)"
        )
    } else if include_invalid {
        match compile_user_regex(window_name, true) {
            UserRegex::Invalid(e) => format!(
                "Window title pattern {window_name:?} is not a valid regular expression ({e}); treating as no match"
            ),
            _ => return false,
        }
    } else {
        return false;
    };
    match host {
        Some(host) => {
            host.queue_backend_warning(&format!("unmatchable-window-regex:{window_name}"), msg)
        }
        None => {
            static LOGGED: std::sync::OnceLock<
                std::sync::Mutex<std::collections::HashSet<String>>,
            > = std::sync::OnceLock::new();
            let logged = LOGGED.get_or_init(|| std::sync::Mutex::new(Default::default()));
            let key = window_name.to_string();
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
    true
}

// ---------- IF WINDOW EXISTS ----------

/// `IfWindowExistsCommand`.
pub struct IfWindowExistsCommand {
    pub window_name: String,
    pub treat_as_regex: bool,
}

impl MacroCommand for IfWindowExistsCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like IF MESSAGE / IF CLIPBOARD: a stop
        // landing after the worker's boundary check must not still
        // queue the regex warning, enumerate windows, or apply the
        // branch jump into a branch that never ran.
        if ctx.playback.is_stopped() {
            return None;
        }
        // .NET-only syntax (AC20) and invalid patterns both return
        // no-match from every backend; this only adds the warning —
        // the silent `false` stops being silent.
        if self.treat_as_regex {
            warn_unmatchable_window_regex(Some(ctx.host), &self.window_name);
            if ctx.playback.is_stopped() {
                // Stopped while the warning queued: no enumeration
                // (or backend warning from it) after the abort.
                return None;
            }
        }
        // Stoppable form: a stop landing during the backend
        // enumeration suppresses its warning instead of queueing
        // it for the aborted run.
        let ok = ctx.host.window_exists_for_playback_stoppable(
            &self.window_name,
            self.treat_as_regex,
            &|| ctx.playback.is_stopped(),
        );
        if ctx.playback.is_stopped() {
            // Stopped while enumerating: no branch jump, the
            // playback boundary finishes the run.
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF WINDOW EXISTS"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF WINDOW EXISTS".to_string(), self.window_name.clone()]
    }
    fn to_line(&self) -> String {
        // Escape the field separator like every other caption command
        // (IF WINDOW IN FOCUS / WAIT FOR / CLOSE / SWITCH / MOVE): the
        // parser unescapes ` :: ` back to ` : `, so emitting the caption
        // raw truncated it at the first ` : ` on reload and shifted the
        // regex flag into the wrong field.
        let caption = self.window_name.replace(" : ", " :: ");
        // Caption ending in " :" (regex off is its load default):
        // sacrificial form, or the canonical tail re-splits it —
        // unless the written form unescapes to a different
        // caption (`a :: :` -> `a : :`), which the canonical
        // tail below reloads exact instead.
        if !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&caption)
            && crate::mcr::unescape_title(&caption) == self.window_name
        {
            return format!("IF WINDOW EXISTS : {caption} :");
        }
        let line = |caption: &str| {
            format!(
                "IF WINDOW EXISTS : {} : {}",
                caption,
                flag(self.treat_as_regex)
            )
        };
        let expected = crate::command::WindowCaptionDialogFields {
            window_caption: self.window_name.clone(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.window_name, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::WindowCaption(f)) if f == expected
                    )
            })
        });
        line(&caption)
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfWindowExistsForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WindowCaption(
            crate::command::WindowCaptionDialogFields {
                window_caption: self.window_name.clone(),
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WindowCaption(f) = fields {
            self.window_name = f.window_caption.clone();
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

// ---------- IF WINDOW IN FOCUS ----------

/// `IfWindowInFocusCommand`.
pub struct IfWindowInFocusCommand {
    pub window_name: String,
    pub treat_as_regex: bool,
}

impl IfWindowInFocusCommand {
    /// Condition check shared by `process` and the edit dialog's
    /// `btnTest` — only `ctx.host`/`host` is read, so the signature takes
    /// the host directly.
    fn evaluate(&self, host: &dyn crate::host::PlatformHost) -> bool {
        // A blank caption is invalid in the edit dialog, but a
        // hand-edited macro file can still carry one. It must match
        // nothing, like IF WINDOW EXISTS: the empty pattern is an
        // unanchored `Like`/regex match against EVERY foreground
        // title (and a spaces-only one matches any title containing
        // spaces), so the gated body would run no matter which
        // window is focused. An ignorable-only caption names
        // nothing the same way (see `window_caption_is_blank`).
        // Explicit match-any spellings (`*`, `.*`) keep working.
        if window_caption_is_blank(&self.window_name) {
            return false;
        }
        let Some(title) = host.foreground_window_title() else {
            return false;
        };
        if title.is_empty() {
            return false;
        }
        if self.treat_as_regex {
            // `new Regex(name, IgnoreCase).IsMatch(title)` — unanchored,
            // case-insensitive search. A pattern using .NET-only syntax
            // (conditionals, balancing groups, `\G`) is valid C# but
            // neither engine can evaluate it: treat it as no-match (AC20)
            // instead of the old silent `false` on one path and
            // panic-into-TRUE-branch on the playback path — a condition
            // that cannot be evaluated must never execute its gated body.
            // Only reached from the edit dialog's btnTest (`eval_condition`
            // returns bool and
            // can't express the specified throw); playback's `process` keeps the
            // panic for patterns invalid in .NET too.
            return match compile_user_regex(&self.window_name, true) {
                UserRegex::Ready(re) => re.is_match(&title),
                UserRegex::Fancy(re) => fancy_is_match_warned(&re, &title, &self.window_name, None),
                UserRegex::Balancing(re) => re.is_match(&title),
                UserRegex::UnsupportedDotNet(_what) => {
                    // btnTest path: stderr-only, once per pattern.
                    warn_unmatchable_window_regex(None, &self.window_name);
                    false
                }
                UserRegex::Invalid(_) => false,
            };
        }
        if title == self.window_name {
            return true;
        }
        like(&title, &self.window_name)
    }

    /// `btnTest_Click`-facing variant of [`evaluate`]: `None` when the specified
    /// `new Regex(name, IgnoreCase)` ctor would throw — i.e. an invalid
    /// pattern AND a non-empty foreground title (the same ordering
    /// `EvaluateCondition` uses: the title check precedes the regex
    /// construction). `BaseEditIfForm.btnTest_Click` catches that throw
    /// and shows "Error. Could not test the IF command." — the dialog
    /// maps `None` to exactly that message. A pattern using .NET-only
    /// syntax is NOT `None`: it is valid C#, so playback evaluates it as
    /// no-match (AC20) and the Test button mirrors that as `Some(false)`.
    pub fn eval_condition_checked(&self, host: &dyn crate::host::PlatformHost) -> Option<bool> {
        // Blank caption (hand-edited file; the dialog rejects it):
        // no match, never an error — see `evaluate`.
        if window_caption_is_blank(&self.window_name) {
            return Some(false);
        }
        let Some(title) = host.foreground_window_title() else {
            return Some(false);
        };
        if title.is_empty() {
            return Some(false);
        }
        if self.treat_as_regex {
            return match compile_user_regex(&self.window_name, true) {
                UserRegex::Ready(re) => Some(re.is_match(&title)),
                UserRegex::Fancy(re) => {
                    Some(fancy_is_match_warned(&re, &title, &self.window_name, None))
                }
                UserRegex::Balancing(re) => Some(re.is_match(&title)),
                UserRegex::UnsupportedDotNet(_what) => {
                    warn_unmatchable_window_regex(None, &self.window_name);
                    Some(false)
                }
                UserRegex::Invalid(_) => None,
            };
        }
        if title == self.window_name {
            return Some(true);
        }
        Some(like(&title, &self.window_name))
    }
}

impl IfWindowInFocusCommand {
    /// Evaluation + branch jump; `process` wraps it with the entry
    /// and post-evaluation stop checks.
    fn process_evaluated(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Blank caption (hand-edited file; the dialog rejects it):
        // match nothing and take the ELSE branch in either mode,
        // like IF WINDOW EXISTS — see `evaluate`. The regex arm
        // below bypasses `evaluate`, so the gate lives here too.
        if window_caption_is_blank(&self.window_name) {
            return Some(skip_to_else_or_endif(ctx));
        }
        if self.treat_as_regex {
            // `new Regex(name, IgnoreCase)` throws ArgumentException on
            // an invalid pattern. The regex is only built when a
            // non-empty title exists, like `EvaluateCondition`'s early
            // `IsNullOrEmpty` return.
            // EXCEPTION (AC20): a pattern using .NET-only syntax
            // (conditionals, balancing groups, `\G`) is VALID C# — the
            // specified evaluates it — so panicking would take the TRUE
            // branch for a condition that was never evaluated. Those
            // patterns take the false branch instead (jump to ELSE/ENDIF),
            // with a log line.
            if let Some(title) = ctx.host.foreground_window_title() {
                if !title.is_empty() {
                    match compile_user_regex(&self.window_name, true) {
                        UserRegex::Ready(re) => return if_process(re.is_match(&title), ctx),
                        UserRegex::Fancy(re) => {
                            // Step-limit abort warns once per
                            // pattern through the GUI queue, like
                            // the unsupported case below. A stop
                            // landing mid-match suppresses the
                            // warning: the run is already ending.
                            let host = ctx.host;
                            let playback = &*ctx.playback;
                            let warn = |key: &str, msg: String| {
                                if !playback.is_stopped() {
                                    host.queue_backend_warning(key, msg);
                                }
                            };
                            return if_process(
                                fancy_is_match_warned(&re, &title, &self.window_name, Some(&warn)),
                                ctx,
                            );
                        }
                        UserRegex::Balancing(re) => {
                            let host = ctx.host;
                            let playback = &*ctx.playback;
                            let warn = |key: &str, msg: String| {
                                if !playback.is_stopped() {
                                    host.queue_backend_warning(key, msg);
                                }
                            };
                            return if_process(re.is_match_warned(&title, Some(&warn)), ctx);
                        }
                        UserRegex::UnsupportedDotNet(_what) => {
                            // Queue for the GUI, once per pattern —
                            // stderr per execution was invisible in
                            // the GUI and spammed headless loops.
                            if !ctx.playback.is_stopped() {
                                warn_unmatchable_window_regex(Some(ctx.host), &self.window_name);
                            }
                            return Some(skip_to_else_or_endif(ctx));
                        }
                        UserRegex::Invalid(e) => {
                            // Report and take the ELSE branch instead of
                            // panicking into the engine's catch_unwind,
                            // which would continue inside the IF body as
                            // if the condition were true (same rule as
                            // IF ITERATION MOD 0). No dialog when a stop
                            // already landed during the title query.
                            if !ctx.playback.is_stopped() {
                                ctx.playback.show_message(&format!(
                                    "Error executing command '{}':\nparsing \"{}\": {e}",
                                    self.command_name(),
                                    self.window_name
                                ));
                            }
                            return Some(skip_to_else_or_endif(ctx));
                        }
                    }
                }
            }
            return Some(skip_to_else_or_endif(ctx));
        }
        if_process(self.evaluate(ctx.host), ctx)
    }
}

impl MacroCommand for IfWindowInFocusCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like IF MESSAGE / IF CLIPBOARD: a stop
        // landing after the worker's boundary check must not still
        // query the foreground window, queue a warning, pop the
        // invalid-regex dialog, or apply the branch jump into a
        // branch that never ran.
        if ctx.playback.is_stopped() {
            return None;
        }
        let jump = self.process_evaluated(ctx);
        if ctx.playback.is_stopped() {
            // Stopped during the evaluation or its dialog: no
            // branch jump, the playback boundary finishes the run.
            return None;
        }
        jump
    }
    fn command_name(&self) -> &'static str {
        "IF WINDOW IN FOCUS"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF WINDOW IN FOCUS".to_string(), self.window_name.clone()]
    }
    fn to_line(&self) -> String {
        let caption = self.window_name.replace(" : ", " :: ");
        if !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&caption)
            && crate::mcr::unescape_title(&caption) == self.window_name
        {
            return format!("IF WINDOW IN FOCUS : {caption} :");
        }
        let line = |caption: &str| {
            format!(
                "IF WINDOW IN FOCUS : {} : {}",
                caption,
                flag(self.treat_as_regex)
            )
        };
        let expected = crate::command::WindowCaptionDialogFields {
            window_caption: self.window_name.clone(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.window_name, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::WindowCaption(f)) if f == expected
                    )
            })
        });
        line(&caption)
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfWndInFocusForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WindowCaption(
            crate::command::WindowCaptionDialogFields {
                window_caption: self.window_name.clone(),
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WindowCaption(f) = fields {
            self.window_name = f.window_caption.clone();
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

// ---------- IF PROCESS EXISTS ----------

/// `IfProcessExistsCommand`.
pub struct IfProcessExistsCommand {
    pub process_name: String,
    pub treat_as_regex: bool,
}

impl MacroCommand for IfProcessExistsCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like IF MESSAGE / IF CLIPBOARD: a stop
        // landing after the worker's boundary check must not still
        // enumerate processes, pop the invalid-regex dialog below,
        // or apply the branch jump into a branch that never ran.
        if ctx.playback.is_stopped() {
            return None;
        }
        // A blank name (hand-edited file; the edit dialog rejects
        // it, ".exe" alone included) must match
        // nothing, like IF WINDOW EXISTS / IN FOCUS with a blank
        // caption: the matcher strips it to the empty pattern,
        // which matches EVERY running process, so the gated body
        // would run unconditionally. Explicit match-any spellings
        // (`*`, `.*`) keep working.
        if wait_process_name_is_blank(&self.process_name) {
            return if_process(false, ctx);
        }
        // NOTE: C# falls back to a `ps` scan when Host.ProcessExists is null;
        // the PlatformHost trait cannot express "unsupported", so hosts that
        // don't implement process_exists report false (see bead report).
        // The checked variant reports `None` for a regex invalid in .NET
        // too: report the error and take the ELSE branch instead of
        // panicking into the engine's catch_unwind, which would continue
        // inside the IF body as if the condition were true (same rule as
        // IF ITERATION MOD 0). WAIT FOR PROCESS keeps the unchecked
        // matcher and its error-and-continue behaviour.
        // The playback variant, not the btnTest checked one: an
        // unsupported pattern queues the warn-once GUI warning
        // instead of the stderr-only log the dialog Test path keeps.
        // The stoppable form: a stop landing during the process
        // enumeration or candidate scan abandons it (no verdict,
        // no warning) instead of enumerating the whole process
        // list first; the stop re-check below then applies no
        // branch jump.
        let ok = match ctx.host.process_exists_checked_for_playback_stoppable(
            &self.process_name,
            self.treat_as_regex,
            &|| ctx.playback.is_stopped(),
        ) {
            Some(ok) => ok,
            None => {
                if !ctx.playback.is_stopped() {
                    ctx.playback.show_message(&format!(
                        "Error executing command '{}':\ninvalid regular expression \"{}\"",
                        self.command_name(),
                        self.process_name
                    ));
                }
                false
            }
        };
        if ctx.playback.is_stopped() {
            // Stopped during the enumeration or the error dialog:
            // no branch jump, the playback boundary finishes the run.
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF PROCESS EXISTS"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF PROCESS EXISTS".to_string(), self.process_name.clone()]
    }
    fn to_line(&self) -> String {
        // Emit the regex flag like IF WINDOW EXISTS / IN FOCUS: the
        // parser already reads it from field 2, so dropping it here
        // silently flipped regex matching off on save->load.
        let name = self.process_name.replace(" : ", " :: ");
        if !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&name)
            && crate::mcr::unescape_title(&name) == self.process_name
        {
            return format!("IF PROCESS EXISTS : {name} :");
        }
        let line = |caption: &str| {
            format!(
                "IF PROCESS EXISTS : {} : {}",
                caption,
                flag(self.treat_as_regex)
            )
        };
        let expected = crate::command::ProcessNameDialogFields {
            process_name: self.process_name.clone(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.process_name, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::ProcessName(f)) if f == expected
                    )
            })
        });
        line(&caption)
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfProcessForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::ProcessName(
            crate::command::ProcessNameDialogFields {
                process_name: self.process_name.clone(),
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::ProcessName(f) = fields {
            self.process_name = f.process_name.clone();
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

// ---------- IF ITERATION EQUALS ----------

/// `IfCurIterCommand`.
pub struct IfCurIterCommand {
    pub iteration_number: i64,
    /// C# property is literally named `MOD`.
    pub mod_flag: bool,
}

impl MacroCommand for IfCurIterCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like IF MESSAGE / IF CLIPBOARD: the
        // evaluation is pure, but a stop landing after the worker's
        // boundary check must not still pop the MOD-0 error dialog
        // below or apply the branch jump into a branch that never
        // ran.
        if ctx.playback.is_stopped() {
            return None;
        }
        // Same condition as `eval_condition` (the edit-dialog `btnTest`
        // path). `IterationNumber == 0` with MOD makes the specified
        // `%` throw DivideByZero — an unhandled worker exception that
        // kills the process. Surviving via the engine's catch_unwind
        // would fall through into the IF body as if the condition were
        // TRUE, running commands the condition never approved; instead
        // report the error and take the ELSE branch, like other
        // unevaluatable IF conditions. (The edit dialog clamps the
        // number to >= 1, so 0 only arrives from a hand-edited file.)
        let ok = match self.eval_condition(ctx.repeaters.last().map(|s| s.iteration)) {
            Some(ok) => ok,
            None => {
                if !ctx.playback.is_stopped() {
                    ctx.playback.show_message(&format!(
                        "Error executing command '{}':\niteration number must not be 0 with MOD",
                        self.command_name()
                    ));
                }
                false
            }
        };
        if ctx.playback.is_stopped() {
            // Stopped while the error dialog was open: no branch
            // jump, the playback boundary finishes the run.
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF ITERATION EQUALS"
    }
    fn describe(&self) -> Vec<String> {
        vec![
            "IF ITERATION".to_string(),
            self.iteration_number.to_string(),
        ]
    }
    fn to_line(&self) -> String {
        format!(
            "IF ITERATION EQUALS : {} : {}",
            self.iteration_number,
            flag(self.mod_flag)
        )
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }

    // ---- EditIfCurIterForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IfCurIter(
            crate::command::IfCurIterDialogFields {
                iteration_number: self.iteration_number,
                mod_flag: self.mod_flag,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IfCurIter(f) = fields {
            self.iteration_number = f.iteration_number;
            self.mod_flag = f.mod_flag;
        }
    }
}

// ---------- IF PIXEL COLOR EQUALS ----------

/// `IfPixelColorCommand`. QUIRK preserved: `relative_coordinates` is parsed
/// and serialized (`R`-prefixed coords) but never used by `EvaluateCondition`
/// — the specified behaviour always queries absolute coordinates.
pub struct IfPixelColorCommand {
    pub relative_coordinates: bool,
    pub x: i32,
    pub y: i32,
    /// 0xRRGGBB.
    pub color: u32,
    pub not_equals: bool,
}

impl MacroCommand for IfPixelColorCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // `GetPixelUintColor` never fails: `GetPixel` returns
        // CLR_INVALID (0xFFFFFFFF), swapped to 0x00FF00FF — so a failed
        // read still feeds the NOTEquals comparison.
        let c = get_pixel_color_stoppable(self.x, self.y, ctx.host, Some(&*ctx.playback))
            .unwrap_or(0x00FF00FF);
        if ctx.playback.is_stopped() {
            // Aborted before/during the read: no branch jump, the
            // playback boundary finishes the run.
            return None;
        }
        let flag = self.color == c;
        if_process(if self.not_equals { !flag } else { flag }, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF PIXEL COLOR EQUALS"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF PIXEL COLOR".to_string(), format!("{:06X}", self.color)]
    }
    fn to_line(&self) -> String {
        let xs = if self.relative_coordinates {
            format!("R{}", self.x)
        } else {
            self.x.to_string()
        };
        let ys = if self.relative_coordinates {
            format!("R{}", self.y)
        } else {
            self.y.to_string()
        };
        format!(
            "IF PIXEL COLOR EQUALS : {} : {} : {} : {}",
            xs,
            ys,
            self.color,
            flag(self.not_equals)
        )
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }
    fn screen_search(&self) -> bool {
        true
    }

    // ---- EditIfPixelForm dialog accessors (batch 3) ----
    //
    // Needed by `btnTest`'s `SaveCommand()`-then-`EvaluateCondition()`
    // path, which mutates the live command before testing it.

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IfPixelColor(
            crate::command::IfPixelColorDialogFields {
                relative_coordinates: self.relative_coordinates,
                x: self.x,
                y: self.y,
                color: self.color,
                not_equals: self.not_equals,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IfPixelColor(f) = fields {
            self.relative_coordinates = f.relative_coordinates;
            self.x = f.x;
            self.y = f.y;
            self.color = f.color;
            self.not_equals = f.not_equals;
        }
    }
}

// ---------- IF PIXEL FOUND ----------

/// `IfPixelFoundCommand`.
pub struct IfPixelFoundCommand {
    /// 0xRRGGBB.
    pub color: u32,
    pub foreground_window_only: bool,
    pub search_in_rect: bool,
    /// File order on disk is top : left : bottom : right.
    pub rectangle_to_search_in: Rect,
}

impl MacroCommand for IfPixelFoundCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        let ok = find_pixel_stoppable(
            self.color,
            self.foreground_window_only,
            self.search_in_rect,
            self.rectangle_to_search_in,
            ctx.host,
            Some(&*ctx.playback),
        )
        .is_some();
        if ctx.playback.is_stopped() {
            return None;
        }
        if_process(ok, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF PIXEL FOUND"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF PIXEL FOUND".to_string(), format!("{:06X}", self.color)]
    }
    fn to_line(&self) -> String {
        let r = self.rectangle_to_search_in;
        format!(
            "IF PIXEL FOUND : {} : {} : {} : {} : {} : {} : {}",
            self.color,
            flag(self.foreground_window_only),
            flag(self.search_in_rect),
            r.top,
            r.left,
            r.bottom,
            r.right
        )
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }
    // NOTE: deliberately NO screen_search() override — the specified
    // PlaybackEngine first-screen 300ms check lists exactly four concrete
    // types (FindPixel/FindImage/IfPixelColor/IfImage); IfPixelFoundCommand
    // is not among them (likely an upstream oversight kept for compatibility).

    // ---- EditIfPixelFoundForm dialog accessors (batch 3) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IfPixelFound(
            crate::command::IfPixelFoundDialogFields {
                color: self.color,
                foreground_window_only: self.foreground_window_only,
                search_in_rect: self.search_in_rect,
                rectangle_to_search_in: self.rectangle_to_search_in,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IfPixelFound(f) = fields {
            self.color = f.color;
            self.foreground_window_only = f.foreground_window_only;
            self.search_in_rect = f.search_in_rect;
            self.rectangle_to_search_in = f.rectangle_to_search_in;
        }
    }
}

// ---------- IF IMAGE ----------

/// `IfImageCommand`. `image_bytes` is the decoded BMP payload (the .mcr
/// file stores it base64-encoded); `None` mirrors the specified `ImageBytes == null`
/// path.
pub struct IfImageCommand {
    pub image_bytes: Option<Vec<u8>>,
    pub position_mouse_to_img: bool,
    pub similarity: i32,
    pub not_found: bool,
    /// Absolute screen rect; `None` = whole screen.
    pub search_region: Option<Rect>,
}

impl IfImageCommand {
    /// UI/dialog-path variant: the reference
    /// `IfImageCommand(string)` ctor has NO try/catch —
    /// `Convert.FromBase64String`/`Image.FromStream` throw and abort the
    /// whole `.mcr` load (the parse path uses [`Self::try_from_base64`]
    /// for that). This lenient variant exists only for dialog drafts
    /// where a bad payload must not crash; invalid base64 yields
    /// `image_bytes: None`.
    /// `Convert.FromBase64String` ignores the four ASCII whitespace
    /// chars (space, tab, CR, LF) — stripped before decoding; other
    /// control chars still fail, matching .NET.
    pub fn from_base64(base64_image: &str) -> Self {
        let image_bytes = if base64_image.is_empty() {
            None
        } else {
            crate::screen_match::decode_base64_payload(base64_image)
        };
        Self {
            image_bytes,
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        }
    }

    /// Parse-path variant: `IfImageCommand(string)` has **no** try/catch
    /// — `Convert.FromBase64String`/`Image.FromStream` throw and abort the
    /// `.mcr` load. Surface that as `Err`.
    pub fn try_from_base64(base64_image: &str) -> Result<Self, String> {
        if base64_image.is_empty() {
            return Ok(Self {
                image_bytes: None,
                position_mouse_to_img: false,
                similarity: 0,
                not_found: false,
                search_region: None,
            });
        }
        let bytes = crate::screen_match::decode_base64_payload(base64_image)
            .ok_or_else(|| format!("invalid base64 image `{base64_image:.32}…`"))?;
        // Validation matches the specified ctor's `Image.FromStream`
        // acceptance (lenient: ICO, truncated BMP) — not the strict
        // `image`-crate set (ENG-4 remainder, AC27).
        if !is_decodable_image(&bytes) {
            return Err("image payload is not a decodable image".to_string());
        }
        Ok(Self {
            image_bytes: Some(bytes),
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        })
    }
}

impl MacroCommand for IfImageCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        let result = self.evaluate(ctx);
        if ctx.playback.is_stopped() {
            return None;
        }
        if_process(result, ctx)
    }
    fn command_name(&self) -> &'static str {
        "IF IMAGE"
    }
    fn describe(&self) -> Vec<String> {
        vec!["IF IMAGE".to_string()]
    }
    fn to_line(&self) -> String {
        // `GetBitmapAsBase64` re-encodes to canonical BMP; storing the
        // decoded bytes and re-encoding base64 is equivalent for the BMP
        // payloads the recorder writes.
        let b64 = self
            .image_bytes
            .as_deref()
            .map(get_bitmap_as_base64)
            .unwrap_or_default();
        let region = self
            .search_region
            .map(|r| format!("{};{};{};{}", r.left, r.top, r.width(), r.height()))
            .unwrap_or_default();
        format!(
            "IF IMAGE : {} : {} : {} : {} : {}",
            b64,
            flag(self.position_mouse_to_img),
            self.similarity,
            flag(self.not_found),
            region
        )
    }
    fn kind(&self) -> CommandKind {
        CommandKind::If
    }
    fn screen_search(&self) -> bool {
        true
    }

    // ---- EditIfImageForm dialog accessors (batch 3) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::IfImage(
            crate::command::IfImageDialogFields {
                image_bytes: self.image_bytes.clone(),
                position_mouse_to_img: self.position_mouse_to_img,
                similarity: self.similarity,
                not_found: self.not_found,
                search_region: self.search_region,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::IfImage(f) = fields {
            self.image_bytes = f.image_bytes.clone();
            self.position_mouse_to_img = f.position_mouse_to_img;
            self.similarity = f.similarity;
            self.not_found = f.not_found;
            self.search_region = f.search_region;
        }
    }
}

impl IfImageCommand {
    fn evaluate(&self, ctx: &mut CommandContext) -> bool {
        // `IfImageCommand.EvaluateCondition` captures FIRST
        // (`GetScreenshotFromRect` = cursor-park + 200 ms + capture),
        // then dereferences the image — a null/undecodable `ImageToFind`
        // NRE-crashes the process AFTER the park/capture side-effects.
        // This implementation keeps the side-effects and takes `not_found` instead
        // of crashing (documented H1 robustness policy).
        // `SearchRegion ?? new Rectangle(0,0,PrimaryScreen.W/H)` —
        // `screen_bounds` is this implementation's union-aware equivalent (bead
        // open-recorder-rs-0uv; negative origins included on macOS).
        let region = self
            .search_region
            .unwrap_or_else(|| established_screen_bounds_stoppable(ctx.host, Some(&*ctx.playback)));
        // Origin-aware capture (bead open-recorder-rs-74h) + cached needle
        // decode (bead open-recorder-rs-fci) — same rationale as FIND IMAGE.
        let Some(cap) =
            capture_with_cursor_park_located_stoppable(region, ctx.host, Some(&*ctx.playback))
        else {
            return self.not_found;
        };
        let Some(bytes) = &self.image_bytes else {
            return self.not_found;
        };
        // Stoppable decode: stop landing mid-decode aborts to
        // not_found, and `process` drops the branch jump when
        // stopped, so no branch is taken after abort.
        let Some(small) = decode_needle_cached_stoppable(bytes, Some(&*ctx.playback)) else {
            return self.not_found;
        };
        let found = search_bitmap_in_capture(
            small.as_ref(),
            &cap,
            ctx.host,
            self.similarity,
            Some(&*ctx.playback),
        );
        let flag = found.is_some();
        // Stop guard: a stop landing during search_bitmap's final
        // row must not move the cursor after abort (FIND PIXEL /
        // FIND IMAGE carry the same guard).
        if flag && self.position_mouse_to_img && !ctx.playback.is_stopped() {
            if let Some(f) = found {
                set_cursor_to_match(f, (cap.origin_x, cap.origin_y), ctx.host);
            }
        }
        if self.not_found {
            !flag
        } else {
            flag
        }
    }
}

// ---------- edit-dialog "Test" evaluation ----------

impl IfPixelColorCommand {
    /// Condition evaluation for the edit dialog's `btnTest` —
    /// `BaseEditIfForm.btnTest_Click` runs `SaveCommand()` then
    /// `EvaluateCondition()`. Identical to the `process` condition minus
    /// flow control; `relative_coordinates` is ignored exactly like the
    /// specified `EvaluateCondition` (see the struct doc).
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        let c = get_pixel_color(self.x, self.y, host).unwrap_or(0x00FF00FF);
        let eq = self.color == c;
        if self.not_equals {
            !eq
        } else {
            eq
        }
    }
}

impl IfPixelFoundCommand {
    /// `btnTest` condition for IF PIXEL FOUND — `find_pixel(...).is_some()`.
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        find_pixel(
            self.color,
            self.foreground_window_only,
            self.search_in_rect,
            self.rectangle_to_search_in,
            host,
        )
        .is_some()
    }
}

// ---------- edit-dialog "Test" evaluation (batch 4) ----------

impl IfClipboardCommand {
    /// Condition evaluation for the edit dialog's `btnTest` —
    /// `BaseEditIfForm.btnTest_Click` runs `SaveCommand()` then
    /// `EvaluateCondition()`. Identical to the `process` condition minus
    /// flow control (the specified `EvaluateCondition` and our `process` both
    /// reduce to `flag != NOTEquals`).
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        let flag =
            crate::clipboard::clipboard_matches(host, &self.compared_text, self.compare_type);
        if self.not_equals {
            !flag
        } else {
            flag
        }
    }

    /// Playback variant of [`Self::eval_condition`]: identical
    /// result, but a stop landing while the clipboard read is
    /// in flight suppresses the read's warning.
    fn eval_condition_stoppable(
        &self,
        host: &dyn crate::host::PlatformHost,
        playback: &dyn crate::host::PlaybackHost,
    ) -> bool {
        let flag = crate::clipboard::clipboard_matches_stoppable(
            host,
            &self.compared_text,
            self.compare_type,
            Some(playback),
        );
        if self.not_equals {
            !flag
        } else {
            flag
        }
    }
}

impl IfCurIterCommand {
    /// `btnTest` condition for IF ITERATION EQUALS. `current_iteration`
    /// is the innermost repeater's `RepeatState.iteration` (`None` =
    /// empty `RepeatersStack` — the specified `Peek()` catch returns `false`).
    ///
    /// Returns `None` where the specified `EvaluateCondition` throws — MOD with
    /// `IterationNumber == 0` (`% 0`); `btnTest_Click`'s catch then shows
    /// "Error. Could not test the IF command."
    pub fn eval_condition(&self, current_iteration: Option<i64>) -> Option<bool> {
        let Some(iteration) = current_iteration else {
            return Some(false);
        };
        if self.mod_flag {
            if self.iteration_number == 0 {
                return None;
            }
            Some((iteration + 1) % self.iteration_number == 0)
        } else {
            Some(iteration + 1 == self.iteration_number)
        }
    }
}

impl IfMessageCommand {
    /// `btnTest` condition for IF MESSAGE — `EvaluateCondition` is just
    /// `PlayList.Host.ConfirmYesNo(MessageText)`, i.e. the YES/NO prompt.
    pub fn eval_condition(&self, playback: &dyn crate::host::PlaybackHost) -> bool {
        playback.confirm_yes_no(&self.message_text)
    }
}

impl IfImageCommand {
    /// `btnTest` condition for IF IMAGE — the same logic as the private
    /// `evaluate`, minus the `CommandContext` (only `ctx.host` was read).
    /// Keeps the `position_mouse_to_img` side effect: the specified
    /// `EvaluateCondition` moves the cursor on a hit too.
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        // `IfImageCommand.EvaluateCondition` captures FIRST
        // (`GetScreenshotFromRect` = cursor-park + 200 ms + capture),
        // then dereferences `ImageToFind` inside `SearchBitmap` — a null
        // image crashes the specified behaviour AFTER the capture side-effects.
        // The reference `btnTest_Click` calls this same
        // `EvaluateCondition`, so Test and playback share the ordering
        // (note: cross-platform design's `EvaluateCondition` checks `ImageBytes == null`
        // first and returns `NOTFound` — an intentional robustness fix;
        // we match the specified behaviour/reference ordering instead). This mirrors
        // the private `evaluate` above.
        let region = self
            .search_region
            .unwrap_or_else(|| established_screen_bounds(host));
        // Same capture-before-decode ordering as `evaluate` above (the
        // `EvaluateCondition` still calls `CaptureWithCursorPark` even
        // when the stored image cannot be decoded). Origin-aware capture
        // + cached needle decode, same as `evaluate` .
        let Some(cap) = capture_with_cursor_park_located(region, host) else {
            return self.not_found;
        };
        let Some(bytes) = &self.image_bytes else {
            return self.not_found;
        };
        let Some(small) = decode_needle_cached(bytes) else {
            return self.not_found;
        };
        // btnTest path: `playbackForm` is null here — no stop check.
        let found = search_bitmap_in_capture(small.as_ref(), &cap, host, self.similarity, None);
        let flag = found.is_some();
        if flag && self.position_mouse_to_img {
            if let Some(f) = found {
                set_cursor_to_match(f, (cap.origin_x, cap.origin_y), host);
            }
        }
        if self.not_found {
            !flag
        } else {
            flag
        }
    }
}

// ---------- edit-dialog "Test" evaluation (batch 2) ----------
//
// `BaseEditIfForm.btnTest_Click` runs `SaveCommand()` then
// `EvaluateCondition()` and shows the bool in a MessageBox. These are the
// batch-2 `EvaluateCondition` ports — same shape as the batch-3
// `eval_condition` methods above: concrete-type helpers taking only the
// `PlatformHost` (the specified reaches the static `Host`).

impl IfFileExistsCommand {
    /// `btnTest` condition for IF FILE EXISTS — the wildcard/existence
    /// check needs no host services (`_host` unused, kept for a uniform
    /// signature across the IF dialogs).
    pub fn eval_condition(&self, _host: &dyn crate::host::PlatformHost) -> bool {
        self.evaluate()
    }

    /// `btnTest_Click`-facing variant: `None` where `evaluate` throws —
    /// the bare-wildcard `Directory.GetFiles("")` ArgumentException the
    /// specified's try/catch turns into "Error. Could not test the IF
    /// command." (playback reports the error and takes the ELSE branch
    /// via `process`).
    pub fn eval_condition_checked(&self, _host: &dyn crate::host::PlatformHost) -> Option<bool> {
        self.evaluate_result().ok()
    }
}

impl IfWindowExistsCommand {
    /// `btnTest` condition for IF WINDOW EXISTS —
    /// `Host.WindowExists(name, regex)`.
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        if self.treat_as_regex {
            // btnTest: stderr-only (see the helper) — no warning
            // dialog stacked on the edit dialog.
            warn_unmatchable_window_regex(None, &self.window_name);
        }
        host.window_exists(&self.window_name, self.treat_as_regex)
    }

    /// `btnTest_Click`-facing variant: `None` where `eval_condition`
    /// panics — an `EnumDesktopWindows` failure inside C#
    /// `GetDesktopWindowsTitles` (which throws; the playback engine's
    /// `catch_unwind` only contains that panic on the playback thread).
    /// The UI's btnTest runs on its own thread, so it must use this
    /// variant — the same pattern as
    /// `IfProcessExistsCommand::eval_condition_checked` and
    /// `IfFileExistsCommand::eval_condition_checked`. (An invalid regex
    /// already returns `false` from `window_exists` itself, not a panic.)
    pub fn eval_condition_checked(&self, host: &dyn crate::host::PlatformHost) -> Option<bool> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.eval_condition(host))).ok()
    }
}

impl IfWindowInFocusCommand {
    /// `btnTest` condition for IF WINDOW IN FOCUS — the private
    /// `evaluate`, minus the `CommandContext` (only `ctx.host` was read).
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        self.evaluate(host)
    }
}

impl IfProcessExistsCommand {
    /// `btnTest` condition for IF PROCESS EXISTS —
    /// `Host.ProcessExists(name, regex)`. A blank name matches
    /// nothing, like playback (see `process`).
    pub fn eval_condition(&self, host: &dyn crate::host::PlatformHost) -> bool {
        if wait_process_name_is_blank(&self.process_name) {
            return false;
        }
        host.process_exists(&self.process_name, self.treat_as_regex)
    }

    /// `btnTest_Click`-facing variant: `None` where the specified
    /// `FindProcessByName` throws (invalid pattern → `new Regex`
    /// ArgumentException) — `BaseEditIfForm.btnTest_Click`'s
    /// catch-all shows "Error. Could not test the IF command." for it.
    /// A blank name does NOT throw — it matches nothing, like
    /// playback (see `process`).
    pub fn eval_condition_checked(&self, host: &dyn crate::host::PlatformHost) -> Option<bool> {
        if wait_process_name_is_blank(&self.process_name) {
            return Some(false);
        }
        host.process_exists_checked(&self.process_name, self.treat_as_regex)
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{RepeatState, SharedCommand};
    use crate::host::{PlatformHost, PlaybackHost, ScreenCaptureRgb24};
    use crate::settings::Settings;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct Stub {
        kind: CommandKind,
    }

    impl MacroCommand for Stub {
        fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "STUB"
        }
        fn to_line(&self) -> String {
            "STUB".to_string()
        }
        fn kind(&self) -> CommandKind {
            self.kind
        }
    }

    #[derive(Default)]
    struct MockHost {
        clipboard: Option<String>,
        fg_title: Option<String>,
        window_exists: bool,
        process_exists: bool,
        process_invalid_regex: bool,
        process_playback_calls: Mutex<usize>,
        pixel: Option<u32>,
        capture: Option<ScreenCaptureRgb24>,
        fg_rect: Option<Rect>,
        width: i32,
        height: i32,
        /// `(key, message)` pairs queued via `queue_backend_warning`,
        /// deduplicated by key like the real GUI backends.
        backend_warnings: Mutex<Vec<(String, String)>>,
        capture_calls: std::sync::atomic::AtomicUsize,
        pixel_calls: std::sync::atomic::AtomicUsize,
        clipboard_calls: std::sync::atomic::AtomicUsize,
        fg_title_calls: std::sync::atomic::AtomicUsize,
        window_exists_calls: std::sync::atomic::AtomicUsize,
        cursor: Mutex<Option<(i32, i32)>>,
        set_cursor_calls: Mutex<Vec<(i32, i32)>>,
    }

    impl PlatformHost for MockHost {
        fn clipboard_get_text(&self) -> Option<String> {
            self.clipboard_calls.fetch_add(1, Ordering::SeqCst);
            self.clipboard.clone()
        }
        fn foreground_window_title(&self) -> Option<String> {
            self.fg_title_calls.fetch_add(1, Ordering::SeqCst);
            self.fg_title.clone()
        }
        fn window_exists(&self, _title: &str, _re: bool) -> bool {
            self.window_exists_calls.fetch_add(1, Ordering::SeqCst);
            self.window_exists
        }
        fn queue_backend_warning(&self, key: &str, msg: String) {
            let mut warnings = self.backend_warnings.lock().unwrap();
            if !warnings.iter().any(|(k, m)| k == key && m == &msg) {
                warnings.push((key.to_string(), msg));
            }
        }
        fn process_exists(&self, _name: &str, _re: bool) -> bool {
            // Mirror the real backends: an invalid regex panics in the
            // unchecked matcher, the checked variant reports None.
            assert!(!self.process_invalid_regex, "invalid regex");
            self.process_exists
        }
        fn process_exists_checked(&self, _name: &str, _re: bool) -> Option<bool> {
            if self.process_invalid_regex {
                None
            } else {
                Some(self.process_exists)
            }
        }
        fn process_exists_checked_for_playback(&self, name: &str, re: bool) -> Option<bool> {
            *self.process_playback_calls.lock().unwrap() += 1;
            self.process_exists_checked(name, re)
        }
        fn get_pixel_rgb(&self, _x: i32, _y: i32) -> Option<u32> {
            self.pixel_calls.fetch_add(1, Ordering::SeqCst);
            self.pixel
        }
        fn capture_screen_rgb24(&self, _rect: Rect) -> Option<ScreenCaptureRgb24> {
            self.capture_calls.fetch_add(1, Ordering::SeqCst);
            self.capture.clone()
        }
        fn get_cursor_pos(&self) -> Option<(i32, i32)> {
            *self.cursor.lock().unwrap()
        }
        fn set_cursor_pos(&self, x: i32, y: i32) {
            *self.cursor.lock().unwrap() = Some((x, y));
            self.set_cursor_calls.lock().unwrap().push((x, y));
        }
        fn get_foreground_window_rect(&self) -> Option<Rect> {
            self.fg_rect
        }
        fn screen_width(&self) -> i32 {
            self.width
        }
        fn screen_height(&self) -> i32 {
            self.height
        }
    }

    struct MockPlayback {
        stopped: AtomicBool,
        confirm: bool,
    }

    impl PlaybackHost for MockPlayback {
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::Relaxed)
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
        }
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
        fn confirm_yes_no(&self, _text: &str) -> bool {
            self.confirm
        }
    }

    fn cmd(kind: CommandKind) -> SharedCommand {
        Arc::new(Mutex::new(Stub { kind }))
    }

    type CtxParts<'a> = (
        &'a [SharedCommand],
        &'a HashMap<String, usize>,
        &'a mut Vec<RepeatState>,
        &'a dyn PlatformHost,
        &'a mut dyn PlaybackHost,
        &'a Settings,
    );

    fn run(
        index: usize,
        parts: CtxParts,
        f: impl FnOnce(&mut CommandContext) -> Option<usize>,
    ) -> Option<usize> {
        let (cmds, labels, repeaters, host, playback, settings) = parts;
        let (own_kind, own_mouse_event_code) = crate::command::probe(cmds, index);
        let mut cx = CommandContext {
            index,
            commands: cmds,
            label_commands: labels,
            repeaters,
            host,
            playback,
            settings,
            own_kind,
            own_mouse_event_code,
            compiled_runner: false,
            structure: None,
        };
        f(&mut cx)
    }

    fn base_parts<'a>(
        commands: &'a [SharedCommand],
        labels: &'a HashMap<String, usize>,
        repeaters: &'a mut Vec<RepeatState>,
        host: &'a MockHost,
        playback: &'a mut MockPlayback,
        settings: &'a Settings,
    ) -> CtxParts<'a> {
        (commands, labels, repeaters, host, playback, settings)
    }

    // IF + ELSE + ENDIF layout: [0]=IF, [1]=ELSE, [2]=ENDIF.
    fn if_layout() -> Vec<SharedCommand> {
        vec![
            cmd(CommandKind::If),
            cmd(CommandKind::Else),
            cmd(CommandKind::EndIf),
        ]
    }

    #[test]
    fn if_message_uses_confirm_yes_no() {
        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: true,
        };
        let settings = Settings::default();
        let mut c = IfMessageCommand {
            message_text: "hi".into(),
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        playback.confirm = false;
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
    }

    #[test]
    fn if_message_stopped_never_prompts_or_branches() {
        // A stop landing after the worker's boundary check must not
        // pop the blocking Yes/No dialog (entry check, like MESSAGE
        // BOX / SET CLIPBOARD), and a stop landing while the dialog
        // is open must not apply the branch jump afterwards (the
        // screen-IF rule) — the boundary finishes the run either way.
        struct StopHost {
            stopped: AtomicBool,
            stop_on_confirm: bool,
            confirm_calls: std::sync::atomic::AtomicUsize,
        }
        impl PlaybackHost for StopHost {
            fn is_stopped(&self) -> bool {
                self.stopped.load(Ordering::Relaxed)
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
            fn confirm_yes_no(&self, _text: &str) -> bool {
                self.confirm_calls.fetch_add(1, Ordering::Relaxed);
                if self.stop_on_confirm {
                    self.stopped.store(true, Ordering::Relaxed);
                }
                false
            }
        }
        let commands = if_layout();
        let labels = HashMap::new();
        let host = MockHost::default();
        let settings = Settings::default();
        for (stopped_at_entry, stop_on_confirm, expect_calls) in
            [(true, false, 0), (false, true, 1)]
        {
            let mut repeaters = Vec::new();
            let mut playback = StopHost {
                stopped: AtomicBool::new(stopped_at_entry),
                stop_on_confirm,
                confirm_calls: std::sync::atomic::AtomicUsize::new(0),
            };
            let (own_kind, own_mouse_event_code) = crate::command::probe(&commands, 0);
            let mut cx = CommandContext {
                index: 0,
                commands: &commands,
                label_commands: &labels,
                repeaters: &mut repeaters,
                host: &host,
                playback: &mut playback,
                settings: &settings,
                own_kind,
                own_mouse_event_code,
                compiled_runner: false,
                structure: None,
            };
            let mut c = IfMessageCommand {
                message_text: "continue?".into(),
            };
            assert_eq!(
                c.process(&mut cx),
                None,
                "stopped_at_entry={stopped_at_entry} stop_on_confirm={stop_on_confirm}"
            );
            assert_eq!(
                playback.confirm_calls.load(Ordering::Relaxed),
                expect_calls,
                "stopped_at_entry={stopped_at_entry} stop_on_confirm={stop_on_confirm}"
            );
        }
    }

    #[test]
    fn if_clipboard_equals_variants() {
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();

        let cases: Vec<(Option<String>, ClipboardCompareType, bool, bool)> = vec![
            // (clipboard, compare_type, not_equals, expect_true_branch)
            (
                Some("hello".into()),
                ClipboardCompareType::Equals,
                false,
                true,
            ),
            (
                Some("hello".into()),
                ClipboardCompareType::Equals,
                true,
                false,
            ),
            (
                Some("say hello world".into()),
                ClipboardCompareType::Contains,
                false,
                true,
            ),
            (
                Some("5".into()),
                ClipboardCompareType::GreaterThan,
                false,
                true,
            ), // 5 > 3
            (
                Some("2".into()),
                ClipboardCompareType::GreaterThan,
                false,
                false,
            ),
            (Some("".into()), ClipboardCompareType::Empty, false, true),
            (None, ClipboardCompareType::Empty, false, true),
            // Empty + NOTEquals inverts: "x" is not empty -> condition true.
            (Some("x".into()), ClipboardCompareType::Empty, true, true),
        ];
        for (clip, ct, ne, expect_true_branch) in cases {
            let mut repeaters = Vec::new();
            let host = MockHost {
                clipboard: clip,
                ..Default::default()
            };
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                confirm: false,
            };
            let mut c = IfClipboardCommand {
                compared_text: "3".into(),
                contains: false,
                not_equals: ne,
                compare_type: ct,
            };
            if matches!(
                ct,
                ClipboardCompareType::Contains | ClipboardCompareType::Equals
            ) {
                c.compared_text = "hello".into();
            }
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            let got = run(0, parts, |cx| c.process(cx));
            assert_eq!(got.is_none(), expect_true_branch, "case {:?} {:?}", ct, ne);
            assert_eq!(got, if expect_true_branch { None } else { Some(1) });
        }
    }

    #[test]
    fn if_clipboard_stopped_never_reads_or_branches() {
        // A stop landing after the worker's boundary check must not
        // still read the clipboard (a portal read can block, an
        // oversize one queues a warning) or apply the branch jump
        // (entry check, like IF MESSAGE); a stop landing while the
        // read is in flight must not apply the jump either. The
        // clipboard below never equals the compared text, so an
        // unguarded run would jump to the ELSE at index 1.
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();
        let make_cmd = || IfClipboardCommand {
            compared_text: "hello".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        };

        // Stopped at entry: no read, no jump.
        let mut repeaters = Vec::new();
        let host = MockHost {
            clipboard: Some("other".into()),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(true),
            confirm: false,
        };
        let mut c = make_cmd();
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
        assert_eq!(host.clipboard_calls.load(Ordering::SeqCst), 0);

        // Stop lands during the read: the read happened, the jump
        // must not.
        struct StopOnReadHost {
            stopped: Arc<AtomicBool>,
        }
        impl PlatformHost for StopOnReadHost {
            fn clipboard_get_text(&self) -> Option<String> {
                self.stopped.store(true, Ordering::Relaxed);
                Some("other".into())
            }
        }
        struct SharedStopPlayback {
            stopped: Arc<AtomicBool>,
        }
        impl PlaybackHost for SharedStopPlayback {
            fn is_stopped(&self) -> bool {
                self.stopped.load(Ordering::Relaxed)
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let host = StopOnReadHost {
            stopped: stopped.clone(),
        };
        let mut playback = SharedStopPlayback { stopped };
        let mut repeaters = Vec::new();
        let mut c = make_cmd();
        let (own_kind, own_mouse_event_code) = crate::command::probe(&commands, 0);
        let mut cx = CommandContext {
            index: 0,
            commands: &commands,
            label_commands: &labels,
            repeaters: &mut repeaters,
            host: &host,
            playback: &mut playback,
            settings: &settings,
            own_kind,
            own_mouse_event_code,
            compiled_runner: false,
            structure: None,
        };
        assert_eq!(c.process(&mut cx), None);
    }

    #[test]
    fn if_clipboard_stop_mid_read_queues_no_warning() {
        // A stop landing while the clipboard read is in flight
        // already suppresses the branch jump; it must also
        // suppress the read's warning (oversize approximation /
        // failed read), or the user who just aborted playback
        // still gets a warning dialog for a condition whose
        // branch never ran.
        use crate::host::ClipboardTextRead;

        struct WarnOnReadHost {
            stopped: Arc<AtomicBool>,
            read: ClipboardTextRead,
            warnings: Mutex<Vec<String>>,
        }
        impl PlatformHost for WarnOnReadHost {
            fn clipboard_get_text_capped(&self, _max_bytes: usize) -> ClipboardTextRead {
                self.stopped.store(true, Ordering::Relaxed);
                match &self.read {
                    ClipboardTextRead::Text(text) => ClipboardTextRead::Text(text.clone()),
                    ClipboardTextRead::TooLarge => ClipboardTextRead::TooLarge,
                }
            }
            fn queue_backend_warning(&self, key: &str, _msg: String) {
                self.warnings.lock().unwrap().push(key.to_string());
            }
        }
        struct SharedStopPlayback {
            stopped: Arc<AtomicBool>,
        }
        impl PlaybackHost for SharedStopPlayback {
            fn is_stopped(&self) -> bool {
                self.stopped.load(Ordering::Relaxed)
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
        }

        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();
        for read in [ClipboardTextRead::TooLarge, ClipboardTextRead::Text(None)] {
            let stopped = Arc::new(AtomicBool::new(false));
            let host = WarnOnReadHost {
                stopped: stopped.clone(),
                read,
                warnings: Mutex::new(Vec::new()),
            };
            let mut playback = SharedStopPlayback { stopped };
            let mut repeaters = Vec::new();
            let mut c = IfClipboardCommand {
                compared_text: "hello".into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::Contains,
            };
            let (own_kind, own_mouse_event_code) = crate::command::probe(&commands, 0);
            let mut cx = CommandContext {
                index: 0,
                commands: &commands,
                label_commands: &labels,
                repeaters: &mut repeaters,
                host: &host,
                playback: &mut playback,
                settings: &settings,
                own_kind,
                own_mouse_event_code,
                compiled_runner: false,
                structure: None,
            };
            assert_eq!(c.process(&mut cx), None);
            assert!(
                host.warnings.lock().unwrap().is_empty(),
                "warnings {:?}",
                host.warnings.lock().unwrap()
            );
        }
    }

    #[test]
    fn remaining_ifs_stopped_never_evaluate_warn_dialog_or_branch() {
        // IF FILE EXISTS / WINDOW EXISTS / WINDOW IN FOCUS / PROCESS
        // EXISTS / ITERATION carry the same entry + post-evaluation
        // stop checks as IF MESSAGE / IF CLIPBOARD: a stop landing
        // after the worker's boundary check must not enumerate,
        // queue a warning, pop an error dialog, or apply the ELSE
        // jump (moving the reported last-played position into a
        // branch that never ran); a stop landing during evaluation
        // or its dialog must not apply the jump either. Every
        // command below would otherwise take the ELSE at index 1.
        struct RecordingPlayback {
            stopped: Arc<AtomicBool>,
            messages: Mutex<Vec<String>>,
            stop_on_message: bool,
        }
        impl PlaybackHost for RecordingPlayback {
            fn is_stopped(&self) -> bool {
                self.stopped.load(Ordering::Relaxed)
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
            fn show_message(&self, text: &str) {
                self.messages.lock().unwrap().push(text.to_string());
                if self.stop_on_message {
                    self.stopped.store(true, Ordering::Relaxed);
                }
            }
        }
        fn recording(stopped: bool) -> RecordingPlayback {
            RecordingPlayback {
                stopped: Arc::new(AtomicBool::new(stopped)),
                messages: Mutex::new(Vec::new()),
                stop_on_message: false,
            }
        }
        fn one_repeater() -> Vec<RepeatState> {
            vec![RepeatState {
                command_index: 0,
                repeat_count: 3,
                iteration: 0,
                nested_prefix: false,
            }]
        }
        fn run_with(
            commands: &[SharedCommand],
            host: &dyn PlatformHost,
            playback: &mut RecordingPlayback,
            f: impl FnOnce(&mut CommandContext) -> Option<usize>,
        ) -> Option<usize> {
            run_with_repeaters(commands, host, playback, Vec::new(), f)
        }
        fn run_with_repeaters(
            commands: &[SharedCommand],
            host: &dyn PlatformHost,
            playback: &mut RecordingPlayback,
            mut repeaters: Vec<RepeatState>,
            f: impl FnOnce(&mut CommandContext) -> Option<usize>,
        ) -> Option<usize> {
            let labels = HashMap::new();
            let settings = Settings::default();
            let (own_kind, own_mouse_event_code) = crate::command::probe(commands, 0);
            let mut cx = CommandContext {
                index: 0,
                commands,
                label_commands: &labels,
                repeaters: &mut repeaters,
                host,
                playback,
                settings: &settings,
                own_kind,
                own_mouse_event_code,
                compiled_runner: false,
                structure: None,
            };
            f(&mut cx)
        }

        let commands = if_layout();

        // --- stopped at entry: no evaluation, warning, dialog, jump ---
        // IF FILE EXISTS: a bare wildcard errors (dialog + ELSE).
        let host = MockHost::default();
        let mut playback = recording(true);
        let mut c = IfFileExistsCommand {
            filename: "*.txt".into(),
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );
        assert!(playback.messages.lock().unwrap().is_empty());

        // IF WINDOW EXISTS: an invalid regex warns, then enumerates.
        let host = MockHost::default();
        let mut playback = recording(true);
        let mut c = IfWindowExistsCommand {
            window_name: "(".into(),
            treat_as_regex: true,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );
        assert_eq!(host.window_exists_calls.load(Ordering::SeqCst), 0);
        assert!(host.backend_warnings.lock().unwrap().is_empty());

        // IF WINDOW IN FOCUS: the foreground title is never queried.
        let host = MockHost {
            fg_title: Some("Other".into()),
            ..Default::default()
        };
        let mut playback = recording(true);
        let mut c = IfWindowInFocusCommand {
            window_name: "Nope".into(),
            treat_as_regex: false,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );
        assert_eq!(host.fg_title_calls.load(Ordering::SeqCst), 0);

        // IF PROCESS EXISTS: no enumeration.
        let host = MockHost::default();
        let mut playback = recording(true);
        let mut c = IfProcessExistsCommand {
            process_name: "nope".into(),
            treat_as_regex: false,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );
        assert_eq!(*host.process_playback_calls.lock().unwrap(), 0);

        // IF ITERATION MOD 0 (inside a loop, where MOD 0 errors):
        // no error dialog.
        let host = MockHost::default();
        let mut playback = recording(true);
        let mut c = IfCurIterCommand {
            iteration_number: 0,
            mod_flag: true,
        };
        assert_eq!(
            run_with_repeaters(&commands, &host, &mut playback, one_repeater(), |cx| {
                c.process(cx)
            }),
            None
        );
        assert!(playback.messages.lock().unwrap().is_empty());

        // --- stop lands during evaluation / dialog: no jump ---
        struct StopOnEvalHost {
            stopped: Arc<AtomicBool>,
            process_result: Option<bool>,
        }
        impl PlatformHost for StopOnEvalHost {
            fn foreground_window_title(&self) -> Option<String> {
                self.stopped.store(true, Ordering::Relaxed);
                Some("Other".into())
            }
            fn window_exists(&self, _title: &str, _re: bool) -> bool {
                self.stopped.store(true, Ordering::Relaxed);
                false
            }
            fn process_exists_checked_for_playback(&self, _name: &str, _re: bool) -> Option<bool> {
                self.stopped.store(true, Ordering::Relaxed);
                self.process_result
            }
        }

        // IF WINDOW EXISTS: enumeration happened, the jump must not.
        let mut playback = recording(false);
        let host = StopOnEvalHost {
            stopped: playback.stopped.clone(),
            process_result: Some(false),
        };
        let mut c = IfWindowExistsCommand {
            window_name: "Nope".into(),
            treat_as_regex: false,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );

        // IF WINDOW IN FOCUS, plain mismatch.
        let mut playback = recording(false);
        let host = StopOnEvalHost {
            stopped: playback.stopped.clone(),
            process_result: Some(false),
        };
        let mut c = IfWindowInFocusCommand {
            window_name: "Nope".into(),
            treat_as_regex: false,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );

        // IF WINDOW IN FOCUS, invalid regex: the error dialog is
        // suppressed once stopped, and no jump follows.
        let mut playback = recording(false);
        let host = StopOnEvalHost {
            stopped: playback.stopped.clone(),
            process_result: Some(false),
        };
        let mut c = IfWindowInFocusCommand {
            window_name: "(".into(),
            treat_as_regex: true,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );
        assert!(playback.messages.lock().unwrap().is_empty());

        // IF PROCESS EXISTS, plain false.
        let mut playback = recording(false);
        let host = StopOnEvalHost {
            stopped: playback.stopped.clone(),
            process_result: Some(false),
        };
        let mut c = IfProcessExistsCommand {
            process_name: "nope".into(),
            treat_as_regex: false,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );

        // IF PROCESS EXISTS, invalid regex: dialog suppressed.
        let mut playback = recording(false);
        let host = StopOnEvalHost {
            stopped: playback.stopped.clone(),
            process_result: None,
        };
        let mut c = IfProcessExistsCommand {
            process_name: "(".into(),
            treat_as_regex: true,
        };
        assert_eq!(
            run_with(&commands, &host, &mut playback, |cx| c.process(cx)),
            None
        );
        assert!(playback.messages.lock().unwrap().is_empty());

        // IF ITERATION MOD 0: stop lands while the error dialog is
        // open — the dialog showed, the jump must not.
        let host = MockHost::default();
        let mut playback = recording(false);
        playback.stop_on_message = true;
        let mut c = IfCurIterCommand {
            iteration_number: 0,
            mod_flag: true,
        };
        assert_eq!(
            run_with_repeaters(&commands, &host, &mut playback, one_repeater(), |cx| {
                c.process(cx)
            }),
            None
        );
        assert_eq!(playback.messages.lock().unwrap().len(), 1);
    }

    #[test]
    fn if_iteration_equals_plain_and_mod() {
        let commands = if_layout();
        let labels = HashMap::new();
        let host = MockHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();

        // Empty repeater stack -> false -> jump to ELSE.
        let mut repeaters = Vec::new();
        let mut c = IfCurIterCommand {
            iteration_number: 2,
            mod_flag: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        // iteration counts 0-based; +1 == n.
        let mut repeaters = vec![RepeatState {
            command_index: 0,
            repeat_count: 3,
            iteration: 1,
            nested_prefix: false,
        }];
        let mut c = IfCurIterCommand {
            iteration_number: 2,
            mod_flag: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // MOD: (iter+1) % n == 0 -> iter=2, n=3 -> 3%3==0 true.
        let mut repeaters = vec![RepeatState {
            command_index: 0,
            repeat_count: 3,
            iteration: 2,
            nested_prefix: false,
        }];
        let mut c = IfCurIterCommand {
            iteration_number: 3,
            mod_flag: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // MOD miss: iter=1, n=3 -> 2%3 != 0.
        let mut repeaters = vec![RepeatState {
            command_index: 0,
            repeat_count: 3,
            iteration: 1,
            nested_prefix: false,
        }];
        let mut c = IfCurIterCommand {
            iteration_number: 3,
            mod_flag: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
    }

    #[test]
    fn if_iteration_negative_and_zero_numbers() {
        // Hand-edited files can carry iteration numbers the edit
        // dialog would clamp away. Plain 0 / negative numbers never
        // equal the 1-based current iteration; MOD keeps the usual
        // divisibility meaning for negative divisors (every
        // iteration is a multiple of -1, only every third of -3),
        // and the most negative divisor matches nothing. MOD 0
        // outside any loop is plain false (no repeater to peek),
        // not the unevaluatable case reported inside a loop.
        let plain = |n: i64| IfCurIterCommand {
            iteration_number: n,
            mod_flag: false,
        };
        let modulo = |n: i64| IfCurIterCommand {
            iteration_number: n,
            mod_flag: true,
        };
        for iter in [0, 1, 5] {
            assert_eq!(plain(0).eval_condition(Some(iter)), Some(false));
            assert_eq!(plain(-2).eval_condition(Some(iter)), Some(false));
            assert_eq!(modulo(-1).eval_condition(Some(iter)), Some(true));
            assert_eq!(
                modulo(i64::from(i32::MIN)).eval_condition(Some(iter)),
                Some(false)
            );
        }
        assert_eq!(modulo(-3).eval_condition(Some(2)), Some(true));
        assert_eq!(modulo(-3).eval_condition(Some(1)), Some(false));
        assert_eq!(modulo(0).eval_condition(None), Some(false));
        assert_eq!(modulo(0).eval_condition(Some(0)), None);
        assert_eq!(plain(1).eval_condition(None), Some(false));
    }

    #[test]
    fn if_window_in_focus_exact_like_regex() {
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();

        // Exact match.
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some("Notepad".into()),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let mut c = IfWindowInFocusCommand {
            window_name: "Notepad".into(),
            treat_as_regex: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // Like() wildcard fallback.
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some("Untitled - Notepad".into()),
            ..Default::default()
        };
        let mut c = IfWindowInFocusCommand {
            window_name: "*notepad".into(),
            treat_as_regex: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // Regex, case-insensitive.
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some("My Document - Editor".into()),
            ..Default::default()
        };
        let mut c = IfWindowInFocusCommand {
            window_name: "document.*editor".into(),
            treat_as_regex: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // No foreground title -> false.
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: None,
            ..Default::default()
        };
        let mut c = IfWindowInFocusCommand {
            window_name: "x".into(),
            treat_as_regex: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
    }

    #[test]
    fn if_window_in_focus_blank_caption_matches_nothing() {
        // The edit dialog rejects a blank caption, but a
        // hand-edited file can carry one. The empty pattern is an
        // unanchored `Like`/regex match against every foreground
        // title and a spaces-only one matches any title containing
        // spaces, so the gated body ran no matter which window was
        // focused. Blank now matches nothing in either mode —
        // playback takes the ELSE branch and the Test button
        // reports Some(false), like IF WINDOW EXISTS. Explicit
        // match-any spellings keep working. A caption of only
        // collation-ignorable chars names nothing too: invisible
        // in the list, it must not match even a foreground title
        // literally containing the soft hyphen.
        let commands = if_layout(); // [IF, ELSE, ENDIF]; else = Some(1)
        let labels = HashMap::new();
        let settings = Settings::default();
        // Triple spaces in the title: a spaces-only caption would
        // have matched it before the gate; the soft hyphen is the
        // literal an ignorable-only caption would have matched.
        let host = MockHost {
            fg_title: Some("Untitled\u{AD}   -   Editor".into()),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        for blank in ["", "   ", "\t", "\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}"] {
            for regex in [false, true] {
                let mut c = IfWindowInFocusCommand {
                    window_name: blank.into(),
                    treat_as_regex: regex,
                };
                assert!(!c.eval_condition(&host), "caption {blank:?} regex={regex}");
                assert_eq!(
                    c.eval_condition_checked(&host),
                    Some(false),
                    "caption {blank:?} regex={regex}"
                );
                let mut repeaters = Vec::new();
                let parts = base_parts(
                    &commands,
                    &labels,
                    &mut repeaters,
                    &host,
                    &mut playback,
                    &settings,
                );
                assert_eq!(
                    run(0, parts, |cx| c.process(cx)),
                    Some(1),
                    "caption {blank:?} regex={regex}"
                );
            }
        }
        assert!(host.backend_warnings.lock().unwrap().is_empty());
        for (pattern, regex) in [("*", false), (".*", true)] {
            let mut c = IfWindowInFocusCommand {
                window_name: pattern.into(),
                treat_as_regex: regex,
            };
            assert!(c.eval_condition(&host), "pattern {pattern:?}");
            assert_eq!(c.eval_condition_checked(&host), Some(true));
            let mut repeaters = Vec::new();
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(run(0, parts, |cx| c.process(cx)), None);
        }
    }

    #[test]
    fn if_pixel_color_equals_and_not_equals() {
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();

        let mut repeaters = Vec::new();
        let host = MockHost {
            pixel: Some(0x00FF00),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 1,
            y: 2,
            color: 0x00FF00,
            not_equals: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        let mut repeaters = Vec::new();
        let host = MockHost {
            pixel: Some(0x00FF00),
            ..Default::default()
        };
        let mut c = IfPixelColorCommand {
            relative_coordinates: true,
            x: 1,
            y: 2,
            color: 0xFF0000,
            not_equals: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // No pixel available -> false.
        let mut repeaters = Vec::new();
        let host = MockHost::default();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0,
            not_equals: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
    }

    /// CLR_INVALID sentinel pin (internal notes I26/AC30, audit w4 §4.8):
    /// the reference's `GetPixel` NEVER fails — off-screen/invalid reads
    /// yield `CLR_INVALID` (`0xFFFFFFFF`), which
    /// `SwitchColorFormatBGRRGB` swaps unchecked to `0x00FF00FF`, and
    /// THAT value feeds the EQUALS/NOTEquals comparison. This implementation feeds
    /// `get_pixel_color(...).unwrap_or(0x00FF00FF)`: when BOTH the
    /// `get_pixel_rgb` fast path and the 1x1-capture fallback fail, the
    /// sentinel is compared exactly like the reference. The Windows backend
    /// itself now returns `Some(0x00FF00FF)` for `CLR_INVALID`
    /// (backends/windows/screen.rs:289-313) — cfg(windows), so this
    /// engine-level pin covers the portable half.
    #[test]
    fn if_pixel_color_failed_read_compares_clr_invalid_sentinel() {
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();

        // Host declines BOTH reads (pixel: None, capture: None) ->
        // `get_pixel_color` is None -> the 0x00FF00FF sentinel is used.
        // EQUALS 16711935 (0x00FF00FF) therefore MATCHES a failed read,
        // exactly like the reference's CLR_INVALID swap.
        let host = MockHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 9999,
            y: 9999,
            color: 0x00FF00FF,
            not_equals: false,
        };
        let mut repeaters = Vec::new();
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // NOTEquals on the sentinel is FALSE for a failed read.
        let mut repeaters = Vec::new();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 9999,
            y: 9999,
            color: 0x00FF00FF,
            not_equals: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        // ENG-4 (was a DOCUMENTED RESIDUAL): when `get_pixel_rgb`
        // declines, the 1x1-capture fallback used to mask the sentinel
        // with a black pixel from a clamping/shifting backend. The
        // fallback is now gated on `screen_bounds()`, so an off-screen
        // probe returns None and the reference's 0x00FF00FF sentinel feeds
        // the comparison — EQUALS 0x00FF00FF MATCHES here, exactly like
        // the specified failed `GetPixel`.
        let host = MockHost {
            capture: Some(ScreenCaptureRgb24 {
                width: 1,
                height: 1,
                rgb24: vec![0, 0, 0],
            }),
            ..Default::default()
        };
        let mut repeaters = Vec::new();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 9999,
            y: 9999,
            color: 0x00FF00FF,
            not_equals: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // NOTEquals on the off-screen sentinel is FALSE.
        let mut repeaters = Vec::new();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 9999,
            y: 9999,
            color: 0x00FF00FF,
            not_equals: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        // A REAL black pixel is still black, not the sentinel: an
        // in-bounds probe on a 1x1 screen with a black capture reads
        // Some(0x000000), so EQUALS 0x00FF00FF does NOT match while
        // EQUALS 0x000000 does.
        let host = MockHost {
            width: 1,
            height: 1,
            capture: Some(ScreenCaptureRgb24 {
                width: 1,
                height: 1,
                rgb24: vec![0, 0, 0],
            }),
            ..Default::default()
        };
        let mut repeaters = Vec::new();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0x00FF00FF,
            not_equals: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        let mut repeaters = Vec::new();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0x000000,
            not_equals: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
    }

    #[test]
    fn if_pixel_found_scans_capture() {
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();
        // 2x2 capture: pixels at (0,0)=red,(1,0)=green,(0,1)=blue,(1,1)=white.
        let rgb = vec![0xFF, 0, 0, 0, 0xFF, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF];

        let mut repeaters = Vec::new();
        let host = MockHost {
            width: 2,
            height: 2,
            capture: Some(ScreenCaptureRgb24 {
                width: 2,
                height: 2,
                rgb24: rgb.clone(),
            }),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let mut c = IfPixelFoundCommand {
            color: 0x0000FF,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // Absent color -> jump.
        let mut repeaters = Vec::new();
        let host = MockHost {
            width: 2,
            height: 2,
            capture: Some(ScreenCaptureRgb24 {
                width: 2,
                height: 2,
                rgb24: rgb,
            }),
            ..Default::default()
        };
        let mut c = IfPixelFoundCommand {
            color: 0x123456,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
    }

    #[test]
    fn screen_ifs_stopped_before_capture_never_capture_or_branch() {
        // Stop observed at command entry must not start a capture
        // (Wayland-native first capture can pop portal consent and
        // block seconds for a frame) and must not take the IF branch
        // jump — playback is ending, the next boundary finishes.
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();
        let rgb = vec![0xFF, 0, 0, 0, 0xFF, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF];
        let host = MockHost {
            width: 2,
            height: 2,
            pixel: Some(0xFF0000),
            capture: Some(ScreenCaptureRgb24 {
                width: 2,
                height: 2,
                rgb24: rgb,
            }),
            ..Default::default()
        };
        *host.cursor.lock().unwrap() = Some((0, 0));
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(true),
            confirm: false,
        };

        // IF PIXEL COLOR (would match): no host pixel read.
        let mut repeaters = Vec::new();
        let mut c = IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0xFF0000,
            not_equals: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
        assert_eq!(host.pixel_calls.load(Ordering::SeqCst), 0);

        // IF PIXEL FOUND (absent colour would jump to ELSE): no
        // capture, no jump.
        let mut repeaters = Vec::new();
        let mut c = IfPixelFoundCommand {
            color: 0x123456,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
        assert_eq!(host.capture_calls.load(Ordering::SeqCst), 0);

        // IF IMAGE (not_found would jump): no park, no capture, no jump.
        let mut repeaters = Vec::new();
        let mut c = IfImageCommand {
            image_bytes: None,
            position_mouse_to_img: true,
            similarity: 0,
            not_found: true,
            search_region: None,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
        assert_eq!(host.capture_calls.load(Ordering::SeqCst), 0);
        assert!(host.set_cursor_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn skip_scan_nesting_through_process() {
        // 0 IF(false->skip), 1 IF, 2 ELSE, 3 ENDIF(inner), 4 ELSE, 5 ENDIF(outer)
        // False outer IF must land on index 4 (its own ELSE), skipping the
        // nested IF/ENDIF pair.
        let commands = vec![
            cmd(CommandKind::If),
            cmd(CommandKind::If),
            cmd(CommandKind::Else),
            cmd(CommandKind::EndIf),
            cmd(CommandKind::Else),
            cmd(CommandKind::EndIf),
        ];
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost {
            window_exists: false,
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let mut c = IfWindowExistsCommand {
            window_name: "nope".into(),
            treat_as_regex: false,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(4));
    }

    #[test]
    fn if_window_exists_eval_condition_checked() {
        // ENG-9: the btnTest path runs on the UI thread, where a panic
        // from the backend (e.g. EnumDesktopWindows failure inside
        // GetDesktopWindowsTitles) would escape the engine's playback
        // catch_unwind. The checked variant must turn it into None.
        let cmd = IfWindowExistsCommand {
            window_name: "w".into(),
            treat_as_regex: false,
        };
        let host = MockHost {
            window_exists: true,
            ..Default::default()
        };
        assert_eq!(cmd.eval_condition_checked(&host), Some(true));
        let host = MockHost {
            window_exists: false,
            ..Default::default()
        };
        assert_eq!(cmd.eval_condition_checked(&host), Some(false));

        struct PanickingHost;
        impl PlatformHost for PanickingHost {
            fn window_exists(&self, _title: &str, _treat_as_regex: bool) -> bool {
                panic!("simulated EnumDesktopWindows failure");
            }
        }
        // A backend panic (e.g. EnumDesktopWindows failure) must become
        // None, not escape to the UI thread. (The deliberate panic prints
        // its message via the default hook; it is caught, not fatal.)
        assert_eq!(cmd.eval_condition_checked(&PanickingHost), None);
    }

    #[test]
    fn if_window_exists_invalid_regex_takes_else_branch() {
        // A pattern invalid in .NET too: every backend reports
        // no-match (the specified `catch { match = false }`), so
        // playback takes the ELSE branch and the Test button reports
        // Some(false) — never a panic into the IF body. The process
        // path also warns about the invalid pattern (previously
        // silent, unlike IF WINDOW IN FOCUS / IF PROCESS EXISTS).
        let commands = if_layout(); // [IF, ELSE, ENDIF]; else = Some(1)
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost {
            window_exists: false,
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let mut c = IfWindowExistsCommand {
            window_name: "[".into(),
            treat_as_regex: true,
        };
        assert_eq!(c.eval_condition_checked(&host), Some(false));
        // btnTest must not queue a GUI warning (it would stack on
        // the edit dialog); playback queues it once per pattern —
        // a loop re-executing the IF must not warn per execution,
        // and a second distinct bad pattern must not be suppressed
        // by the first.
        assert!(host.backend_warnings.lock().unwrap().is_empty());
        for _ in 0..2 {
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
        }
        c.window_name = "(".into();
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
        let warnings = host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|(_, m)| m.starts_with("Window title pattern \"")
                    && m.contains("is not a valid")),
            "warnings: {warnings:?}"
        );
    }

    #[test]
    fn unmatchable_window_regex_warns_once_per_pattern_across_commands() {
        // The same bad pattern can reach IF/WAIT WINDOW (the
        // unmatchable helper) and CLOSE/SWITCH/MOVE (the
        // unsupported-only helper) in one macro. Key and message
        // carry the pattern only, so the warn-once gate — identity
        // key + message, mirrored by this MockHost — dialogs once
        // in total, not once per command. A distinct pattern still
        // gets its own warning.
        let host = MockHost::default();
        let pat = "(?(a|b)c|d)Notepad";
        assert!(warn_unmatchable_window_regex(Some(&host), pat));
        assert!(warn_unsupported_window_regex(&host, pat));
        assert!(warn_unmatchable_window_regex(Some(&host), pat));
        assert!(warn_unmatchable_window_regex(Some(&host), "(["));
        assert!(warn_unmatchable_window_regex(Some(&host), "(["));
        // Valid patterns warn nothing through either helper.
        assert!(!warn_unmatchable_window_regex(Some(&host), "Note.*"));
        assert!(!warn_unsupported_window_regex(&host, "Note.*"));
        // Invalid-in-both stays out of the unsupported helper (the
        // window ops keep their existing error surface for it).
        assert!(!warn_unsupported_window_regex(&host, "(["));
        let warnings = host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, format!("unmatchable-window-regex:{pat}"));
        assert!(warnings[0].1.contains(pat), "{warnings:?}");
        assert_eq!(warnings[1].0, "unmatchable-window-regex:([");
    }

    #[test]
    fn if_window_in_focus_step_limit_abort_warns_once_via_gui_queue() {
        // A catastrophic pattern exhausts the backtracking step
        // budget and takes the FALSE branch. That used to log to
        // stderr on every execution and never reach the GUI;
        // playback now queues the warn-once warning (this
        // MockHost dedupes by key + message like the real gate),
        // while the edit-dialog Test path keeps stderr and queues
        // nothing.
        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some(format!("{}b", "a".repeat(24))),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let pat = r"^(a+)+\1$";
        let mut c = IfWindowInFocusCommand {
            window_name: pat.into(),
            treat_as_regex: true,
        };
        assert_eq!(c.eval_condition_checked(&host), Some(false));
        assert!(host.backend_warnings.lock().unwrap().is_empty());
        for _ in 0..2 {
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
        }
        let warnings = host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, format!("regex-match-aborted:{pat}"));
        assert!(warnings[0].1.contains("treating as no match"));
    }

    #[test]
    fn if_process_exists_bad_regex_warns_once_via_gui_queue() {
        // Pin the whole playback wiring for the two unevaluatable
        // process-pattern classes: a pattern using syntax no engine
        // here can evaluate, and a catastrophic pattern aborting at
        // the step limit. Both used to reach stderr only (the abort
        // once per candidate name), invisible in GUI playback. The
        // host below mirrors the GUI backends exactly — checked
        // matcher for the edit-dialog Test, warned matcher queueing
        // through `queue_backend_warning` for playback — so this
        // fails if the command ever routes playback back through
        // the btnTest surface. Branch behaviour is unchanged (ELSE),
        // btnTest queues nothing, and the WAIT FOR PROCESS leg
        // (`process_exists`) shares the same key + message, so the
        // warn-once gate dialogs once across both commands.
        struct ProcessWarnHost {
            names: Vec<String>,
            backend_warnings: Mutex<Vec<(String, String)>>,
        }
        impl PlatformHost for ProcessWarnHost {
            fn queue_backend_warning(&self, key: &str, msg: String) {
                let mut warnings = self.backend_warnings.lock().unwrap();
                if !warnings.iter().any(|(k, m)| k == key && m == &msg) {
                    warnings.push((key.to_string(), msg));
                }
            }
            fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
                crate::backends::process_match::process_name_matches_warned(
                    &self.names,
                    name,
                    treat_as_regex,
                    Some(&|key, msg| self.queue_backend_warning(key, msg)),
                )
            }
            fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
                crate::backends::process_match::process_name_matches_checked(
                    &self.names,
                    name,
                    treat_as_regex,
                )
            }
            fn process_exists_checked_for_playback(
                &self,
                name: &str,
                treat_as_regex: bool,
            ) -> Option<bool> {
                crate::backends::process_match::process_name_matches_checked_warned(
                    &self.names,
                    name,
                    treat_as_regex,
                    Some(&|key, msg| self.queue_backend_warning(key, msg)),
                )
            }
        }
        let host = ProcessWarnHost {
            names: vec!["chrome".into(), format!("{}b", "a".repeat(24))],
            backend_warnings: Mutex::new(Vec::new()),
        };
        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let unsupported = "(?(a|b)c|d)chrome";
        let catastrophic = r"^(a+)+\1$";
        for pat in [unsupported, catastrophic] {
            let mut c = IfProcessExistsCommand {
                process_name: pat.into(),
                treat_as_regex: true,
            };
            // btnTest: same FALSE answer, no queued dialog stacked
            // on the edit dialog (stderr-deduped surface).
            assert_eq!(c.eval_condition_checked(&host), Some(false));
            for _ in 0..2 {
                // `base_parts` is typed to the module MockHost; build
                // the same tuple for this host directly.
                let parts = (
                    commands.as_slice(),
                    &labels,
                    &mut repeaters,
                    &host as &dyn PlatformHost,
                    &mut playback as &mut dyn PlaybackHost,
                    &settings,
                );
                assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
            }
        }
        // WAIT FOR PROCESS polls the unchecked leg: same pattern,
        // same key + message, so still no second warning.
        for _ in 0..2 {
            assert!(!host.process_exists(unsupported, true));
        }
        let warnings = host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert_eq!(
            warnings[0].0,
            format!("unmatchable-process-regex:{unsupported}")
        );
        assert_eq!(warnings[1].0, format!("regex-match-aborted:{catastrophic}"));
        assert!(warnings
            .iter()
            .all(|(_, m)| m.contains("treating as no match")));
    }

    #[test]
    fn if_window_in_focus_nonmatching_lookahead_takes_false_branch() {
        // DOC-4/AC20: a lookahead is valid .NET and `fancy-regex`
        // evaluates it now — "Notepad" has no 'x', so the pattern simply
        // does not match and playback takes the FALSE branch (jump to the
        // ELSE at index 1). It must never panic into the engine's
        // catch_unwind, which would continue inside the IF body (the TRUE
        // branch) for a condition that was never evaluated.
        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some("Notepad".into()),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let mut c = IfWindowInFocusCommand {
            window_name: "(?=x)notepad".into(),
            treat_as_regex: true,
        };
        // The Test-button path agrees: Some(false), not None (the
        // pattern is valid C#, so there is no ctor throw to report).
        assert_eq!(c.eval_condition_checked(&host), Some(false));
        assert!(!c.eval_condition(&host));
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
    }

    #[test]
    fn if_window_in_focus_lookahead_matches() {
        // DOC-4/AC20: a lookahead that DOES match the title takes the TRUE
        // branch — `fancy-regex` evaluates `not(?=epad)` against
        // "Notepad" for real (case-insensitive, like the specified call site).
        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some("Notepad".into()),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let mut c = IfWindowInFocusCommand {
            window_name: "not(?=epad)".into(),
            treat_as_regex: true,
        };
        assert_eq!(c.eval_condition_checked(&host), Some(true));
        assert!(c.eval_condition(&host));
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        // True branch: continue to the next command (None).
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
    }

    #[test]
    fn if_window_in_focus_dotnet_named_group_matches() {
        // DOC-4/AC20: .NET's `(?<name>…)` spelling translates to Rust's
        // `(?P<name>…)` and matches exactly — the pattern never reaches
        // the invalid-pattern path.
        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost {
            fg_title: Some("Notepad".into()),
            ..Default::default()
        };
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();
        let mut c = IfWindowInFocusCommand {
            window_name: "(?<w>not)epad".into(),
            treat_as_regex: true,
        };
        assert_eq!(c.eval_condition_checked(&host), Some(true));
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        // True branch: continue to the next command (None).
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);
    }

    #[test]
    fn if_window_in_focus_invalid_pattern_still_reports_none() {
        // Patterns invalid in .NET too: playback reports the error and
        // takes the ELSE branch; the checked Test-button variant
        // reports None ("Error. Could not test the IF command.").
        let cmd = IfWindowInFocusCommand {
            window_name: "[".into(),
            treat_as_regex: true,
        };
        let host = MockHost {
            fg_title: Some("Notepad".into()),
            ..Default::default()
        };
        assert_eq!(cmd.eval_condition_checked(&host), None);
    }

    #[test]
    fn if_message_trailing_colon_survives_save_reload() {
        // Same trailing-" :" strip as MESSAGE BOX: a prompt ending
        // in " :" (or consisting of just ":") used to lose its tail
        // on save/reload, and ":" vanished as a command entirely.
        // The overlapping " : : " spelling already round-trips in
        // this re-joined last field and must keep doing so.
        for text in [
            "",
            "   ",
            ":",
            " :",
            "abc :",
            "a : :",
            " : :",
            "hello",
            "a : b",
            "a : : b",
            " : : ",
            "d\u{00f2}ng m\u{1ed9}t : ti\u{1ebf}p\r\nd\u{00f2}ng hai \u{1f600}",
        ] {
            let c = IfMessageCommand {
                message_text: text.to_string(),
            };
            let line = c.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            assert_eq!(
                cmds[0].lock().unwrap().describe(),
                vec!["IF MESSAGE".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            assert_eq!(cmds[0].lock().unwrap().to_line(), line, "text {text:?}");
        }
        // A pre-existing line still has one trailing " :" eaten
        // by the strip. The lone-":" line older writers produced
        // used to vanish entirely; the hand-authored-separator
        // rescue now loads it as the ":" prompt it always
        // spelled and re-saves it in the canonical sacrificial
        // form, a fixed point (as for MESSAGE BOX).
        let cmds = crate::mcr::parse_commands("IF MESSAGE : abc :").unwrap();
        assert_eq!(
            cmds[0].lock().unwrap().describe(),
            vec!["IF MESSAGE".to_string(), "abc".to_string()]
        );
        let cmds = crate::mcr::parse_commands("IF MESSAGE : :").unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].lock().unwrap().describe(),
            vec!["IF MESSAGE".to_string(), ":".to_string()]
        );
        assert_eq!(cmds[0].lock().unwrap().to_line(), "IF MESSAGE : : :");
    }

    #[test]
    fn if_clipboard_lone_colon_middle_field_round_trips() {
        // Unlike a last field, a lone ":" in this escaped MIDDLE
        // field re-splits to itself and the flag fields after it
        // stay put, so it is representable exactly.
        let c = IfClipboardCommand {
            compared_text: ":".into(),
            contains: true,
            not_equals: true,
            compare_type: ClipboardCompareType::Contains,
        };
        let line = c.to_line();
        assert_eq!(line, "IF CLIPBOARD EQUALS : : : 1 : 1");
        let cmds = crate::mcr::parse_commands(&line).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].lock().unwrap().describe(),
            vec!["IF CLIPBOARD".to_string(), ":".to_string()]
        );
        assert_eq!(cmds[0].lock().unwrap().to_line(), line);
    }

    #[test]
    fn if_clipboard_overlapping_separator_text_survives_save_reload() {
        // Same middle-field hazard as SET CLIPBOARD: a loaded
        // compared text with overlapping separators ("a : : 1")
        // was written back through the plain escape chain as
        // "a :: : 1", which re-splits with the text's own "1"
        // as notEquals and drops the compare-type field. The
        // writer must pick an encoding that reloads exact.
        for (text, not_equals, compare_type) in [
            ("a : : 1", false, ClipboardCompareType::Equals),
            ("a : : 0", true, ClipboardCompareType::Contains),
            ("x : : 3", false, ClipboardCompareType::GreaterThan),
        ] {
            let c = IfClipboardCommand {
                compared_text: text.into(),
                contains: compare_type == ClipboardCompareType::Contains,
                not_equals,
                compare_type,
            };
            let line = c.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            let reloaded = cmds[0].lock().unwrap();
            assert_eq!(
                reloaded.describe(),
                vec!["IF CLIPBOARD".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            match reloaded.edit_dialog_fields() {
                Some(crate::command::EditDialogFields::IfClip(f)) => {
                    assert_eq!(f.not_equals, not_equals, "text {text:?} line `{line}`");
                    assert_eq!(f.compare_type, compare_type, "text {text:?} line `{line}`");
                }
                other => panic!("unexpected fields {other:?} for line `{line}`"),
            }
            assert_eq!(reloaded.to_line(), line, "text {text:?}");
        }
    }

    #[test]
    fn to_line_formats_match_csharp() {
        assert_eq!(
            IfMessageCommand {
                message_text: "a : b\nc".into()
            }
            .to_line(),
            "IF MESSAGE : a :: b{#crlf#}c"
        );
        assert_eq!(
            IfFileExistsCommand {
                filename: "C:\\x\\*.txt".into()
            }
            .to_line(),
            "IF FILE EXISTS : C:\\x\\*.txt"
        );
        assert_eq!(
            IfClipboardCommand {
                compared_text: "hi : there".into(),
                contains: true,
                not_equals: true,
                compare_type: ClipboardCompareType::Contains,
            }
            .to_line(),
            "IF CLIPBOARD EQUALS : hi :: there : 1 : 1"
        );
        assert_eq!(
            IfWindowExistsCommand {
                window_name: "w".into(),
                treat_as_regex: true
            }
            .to_line(),
            "IF WINDOW EXISTS : w : 1"
        );
        // A caption containing the field separator must escape it, or
        // reload truncates the caption and loses the regex flag (the
        // parser unescapes ` :: ` like the other caption commands).
        assert_eq!(
            IfWindowExistsCommand {
                window_name: "a : b".into(),
                treat_as_regex: true
            }
            .to_line(),
            "IF WINDOW EXISTS : a :: b : 1"
        );
        assert_eq!(
            IfWindowInFocusCommand {
                window_name: "a : b".into(),
                treat_as_regex: false
            }
            .to_line(),
            "IF WINDOW IN FOCUS : a :: b : 0"
        );
        // Regex flag is emitted (parser reads field 2) so it survives
        // save->load instead of silently flipping off.
        assert_eq!(
            IfProcessExistsCommand {
                process_name: "p : q".into(),
                treat_as_regex: true
            }
            .to_line(),
            "IF PROCESS EXISTS : p :: q : 1"
        );
        assert_eq!(
            IfCurIterCommand {
                iteration_number: 3,
                mod_flag: true
            }
            .to_line(),
            "IF ITERATION EQUALS : 3 : 1"
        );
        assert_eq!(
            IfPixelColorCommand {
                relative_coordinates: true,
                x: 5,
                y: 6,
                color: 255,
                not_equals: false
            }
            .to_line(),
            "IF PIXEL COLOR EQUALS : R5 : R6 : 255 : 0"
        );
        assert_eq!(
            IfPixelFoundCommand {
                color: 65535,
                foreground_window_only: true,
                search_in_rect: true,
                rectangle_to_search_in: Rect::new(10, 20, 30, 40),
            }
            .to_line(),
            "IF PIXEL FOUND : 65535 : 1 : 1 : 20 : 10 : 40 : 30"
        );
    }

    #[test]
    fn file_exists_bare_wildcard_takes_else_branch() {
        // `Path.GetDirectoryName("*.txt")` returns `""` (not null), so
        // `Directory.GetFiles("", …)` throws ArgumentException.
        // Playback reports the error and takes the ELSE branch instead
        // of panicking into the body. A bare wildcard must NOT scan ".".
        for name in ["*.txt", "*.*", "?.tmp"] {
            let mut c = IfFileExistsCommand {
                filename: name.to_string(),
            };
            let commands = if_layout();
            let labels = HashMap::new();
            let mut repeaters = Vec::new();
            let host = MockHost::default();
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                confirm: false,
            };
            let settings = Settings::default();
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(
                run(0, parts, |cx| c.process(cx)),
                Some(1),
                "{name} should take the ELSE branch"
            );
        }
    }

    #[test]
    fn file_exists_nul_in_path_is_an_error_not_a_silent_miss() {
        // No file name can contain a NUL: a wildcard pattern
        // carrying one in its name part used to match nothing
        // and silently take the ELSE branch, while the plain
        // spelling errored through the stat. Both report now.
        for name in ["dir\\*\0.txt", "a\0b.txt", "\0"] {
            let c = IfFileExistsCommand {
                filename: name.to_string(),
            };
            assert!(c.evaluate_result().is_err(), "{name:?}");
        }
    }

    #[test]
    fn file_exists_wildcard_and_plain() {
        let dir = std::env::temp_dir().join(format!("or-if-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alpha.txt"), b"x").unwrap();
        std::fs::write(dir.join("beta.log"), b"x").unwrap();

        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();

        let pattern = format!("{}\\*.txt", dir.display());
        let mut c = IfFileExistsCommand { filename: pattern };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        let pattern = format!("{}\\*.xyz", dir.display());
        let mut c = IfFileExistsCommand { filename: pattern };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        let plain = dir.join("alpha.txt").display().to_string();
        let mut c = IfFileExistsCommand { filename: plain };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        // .NET GetFiles "*.*" matches ALL files — extensionless included.
        std::fs::write(dir.join("noext"), b"x").unwrap();
        let pattern = format!("{}\\*.*", dir.display());
        let mut c = IfFileExistsCommand { filename: pattern };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows-separator spelling with an inner directory segment:
    /// the plain branch used `Path::is_file` verbatim and the wildcard
    /// branch handed `read_dir` a directory still containing `\`, so
    /// `sub\alpha.txt` / `sub\*.txt` took the ELSE branch (or the
    /// error path) on Unix even when the file existed.
    #[cfg(unix)]
    #[test]
    fn file_exists_resolves_windows_separator_paths_on_unix() {
        let dir = std::env::temp_dir().join(format!("or-if-winsep-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("alpha.txt"), b"x").unwrap();

        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();

        for filename in [
            format!("{}\\sub\\alpha.txt", dir.display()),
            format!("{}\\sub\\*.txt", dir.display()),
        ] {
            let mut c = IfFileExistsCommand { filename };
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(
                run(0, parts, |cx| c.process(cx)),
                None,
                "existing file via Windows separators must take the THEN branch"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_exists_trailing_dot_star_matches_bare_stem() {
        // Win32 FindFirstFile quirk: `foo.*` matches `foo` (extensionless
        // stem), `foo.` and `foo.bar` — but NOT `foobar`.
        let dir = std::env::temp_dir().join(format!("or-if-stem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("foo"), b"x").unwrap();

        let commands = if_layout();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };
        let settings = Settings::default();

        let pattern = format!("{}\\foo.*", dir.display());
        let mut c = IfFileExistsCommand { filename: pattern };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        // Condition true -> falls through (None), same as the *.txt case.
        assert_eq!(run(0, parts, |cx| c.process(cx)), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Win32/DOS wildcard semantics behind `Directory.GetFiles`:
    /// `*.` is "no extension", a `?` collapses to zero characters
    /// just before a `.` or at the end of the name (DOS_QM), and a
    /// `.` before `?`/`*` matches a literal dot or the end of the
    /// name (DOS_DOT). A Unix-style glob got all three wrong, so
    /// e.g. `report?.csv` missed an existing `report.csv` and
    /// `*.` never matched an extensionless file.
    #[test]
    fn file_exists_wildcard_dos_question_and_trailing_dot() {
        for (pattern, name) in [
            ("*.", "noext"),
            // A single final dot is consumed: still extensionless.
            ("*.", "noext."),
            ("foo*.", "foobar"),
            ("report?.csv", "report.csv"),
            ("report?.csv", "report1.csv"),
            ("foo.???", "foo"),
            ("foo.???", "foo.ab"),
            ("foo.???", "foo.abc"),
            ("*.?", "foo"),
            ("*.?", "foo.a"),
            // `*` crosses the dot and the DOS_DOT then matches the
            // end of the name, so `*.?` in fact matches any name.
            ("*.?", "foo.ab"),
            ("???.txt", "a.txt"),
            ("foo.*", "foo"),
            ("foo.*", "foo.bar"),
            ("*.txt", "a.txt"),
        ] {
            assert!(
                wildcard_match(pattern, name),
                "{pattern} should match {name}"
            );
        }
        for (pattern, name) in [
            ("*.", "a.txt"),
            // The final dot is consumed, but the extension dot
            // before it remains: `*.` is extensionless-only, so a
            // name carrying an extension plus a trailing dot (legal
            // on Linux/macOS) must not match.
            ("*.", "archive.tar."),
            ("foo*.", "foo.bar."),
            ("report?.csv", "report12.csv"),
            ("foo.???", "foo.abcd"),
            ("a?b", "ab"),
            ("foo.*", "foobar"),
            ("*.txt", "a.txtother"),
        ] {
            assert!(
                !wildcard_match(pattern, name),
                "{pattern} should not match {name}"
            );
        }

        // Same through the filesystem path a macro actually takes.
        let dir = std::env::temp_dir().join(format!("or-if-dosglob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("report.csv"), b"x").unwrap();
        std::fs::write(dir.join("noext"), b"x").unwrap();
        for pattern in ["report?.csv", "*."] {
            let c = IfFileExistsCommand {
                filename: format!("{}\\\\{pattern}", dir.display()),
            };
            assert_eq!(c.evaluate_result(), Ok(true), "{}", c.filename);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Case folding and unit pins for the wildcard filter: simple
    /// (1:1) folding, so a character with no simple fold stays one
    /// unit a `?` can span and variant letters fold to their
    /// regular forms; `?` spans one UTF-16 unit, so an astral
    /// character needs two. Full lowercasing got both wrong:
    /// `?.txt` missed the one-character name below and the U+0130
    /// spelling matched a two-character name. Character classes
    /// are not part of this filter (`[...]` is literal), `*` and
    /// `*.*` reach dotfiles and extensionless names, and an empty,
    /// whitespace-only or ignorable-only filename names nothing.
    #[test]
    fn file_exists_wildcard_case_fold_units_and_literal_brackets() {
        for (pattern, name) in [
            ("?.txt", "\u{130}.txt"),
            ("\u{3a3}*.txt", "\u{3c2}a.txt"),
            ("\u{17f}*.txt", "s.txt"),
            ("\u{b5}*.txt", "\u{3bc}.txt"),
            ("ALPHA.*", "alpha.txt"),
            ("??.txt", "\u{1f600}.txt"),
            ("[abc].txt", "[abc].txt"),
            ("*", ".hidden"),
            ("*.*", ".hidden"),
            (".*", ".hidden"),
            ("*.txt", ".txt"),
        ] {
            assert!(
                wildcard_match(pattern, name),
                "{pattern} should match {name}"
            );
        }
        for (pattern, name) in [
            ("\u{130}.txt", "i\u{307}.txt"),
            ("?.txt", "\u{1f600}.txt"),
            ("[abc].txt", "a.txt"),
            ("[!a]*.txt", "b.txt"),
            ("*.", ".hidden"),
            ("", "a.txt"),
            (" *.txt", "a.txt"),
            ("\u{ad}*.txt", "a.txt"),
        ] {
            assert!(
                !wildcard_match(pattern, name),
                "{pattern} should not match {name}"
            );
        }

        for filename in ["", "   ", "\u{ad}"] {
            let c = IfFileExistsCommand {
                filename: filename.to_string(),
            };
            assert_eq!(c.evaluate_result(), Ok(false), "{filename:?}");
        }

        // Same through the filesystem: the wildcard spelling is
        // case-insensitive even where the filesystem is not, and a
        // bracketed pattern does not act as a character class.
        let dir = std::env::temp_dir().join(format!("or-if-fold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ALPHA.txt"), b"x").unwrap();
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        for (pattern, expected) in [
            ("alpha.*", true),
            ("[a]lpha.*", false),
            ("*", true),
            ("*.*", true),
        ] {
            let c = IfFileExistsCommand {
                filename: format!("{}\\{pattern}", dir.display()),
            };
            assert_eq!(c.evaluate_result(), Ok(expected), "{}", c.filename);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hand-edited or generated macro can carry a wildcard
    /// pattern far longer than any file name (the pattern is one
    /// `.mcr` line, names are bounded by the filesystem), and the
    /// matcher runs once per directory entry. The old matcher
    /// allocated a `(pattern + 1) x (name + 1)` bool table per
    /// entry, so a pattern of a million `*` (or `.*` pairs) over a
    /// directory of ordinary long names hung playback for minutes
    /// / OOM-aborted instead of answering — the stop flag is only
    /// checked between commands, so the run could not even be
    /// aborted. Long patterns must answer in time/memory linear
    /// in the pattern with a small constant, with the DOS
    /// semantics unchanged (pinned exhaustively against a naive
    /// reference below for short patterns/names).
    #[test]
    fn file_exists_wildcard_long_pattern_is_not_quadratic() {
        let name = format!("{}.txt", "a".repeat(200));
        assert!(wildcard_match(&"*".repeat(2_000_000), &name));
        // A DOS_QM run consumes the non-dot run and collapses at
        // the dot, leaving `.txt` unmatched; without a dot in
        // the name it consumes to the end and matches.
        assert!(!wildcard_match(&"?".repeat(2_000_000), &name));
        assert!(wildcard_match(&"?".repeat(2_000_000), &"a".repeat(200)));
        assert!(wildcard_match(&".*".repeat(500_000), ".txt"));
        assert!(!wildcard_match(&".*".repeat(500_000), "txt"));
        assert!(!wildcard_match(&"a".repeat(2_000_000), &name));
        assert!(wildcard_match(
            &format!("{}*.txt", "?*".repeat(500_000)),
            &name
        ));

        // Exhaustive short-pattern/name equivalence with the naive
        // token DP (no compression, full table).
        fn reference(pattern: &str, name: &str) -> bool {
            #[derive(Clone, Copy, PartialEq)]
            enum Tok {
                Lit(u16),
                Star,
                DosStar,
                DosQm,
                DosDot,
            }
            let p: Vec<u16> = fold_case_simple(pattern).encode_utf16().collect();
            let n: Vec<u16> = fold_case_simple(name).encode_utf16().collect();
            let (qm, star, dot) = (u16::from(b'?'), u16::from(b'*'), u16::from(b'.'));
            let mut toks = Vec::new();
            let mut i = 0;
            while i < p.len() {
                match p[i] {
                    c if c == qm => toks.push(Tok::DosQm),
                    c if c == star && i + 2 == p.len() && p[i + 1] == dot => {
                        toks.push(Tok::DosStar);
                        i += 1;
                    }
                    c if c == star => toks.push(Tok::Star),
                    c if c == dot
                        && matches!(p.get(i + 1), Some(&next) if next == qm || next == star) =>
                    {
                        toks.push(Tok::DosDot)
                    }
                    c if c == dot && i + 1 == p.len() && i > 0 && p[i - 1] != dot => {}
                    c => toks.push(Tok::Lit(c)),
                }
                i += 1;
            }
            let (tp, nn) = (toks.len(), n.len());
            let mut dp = vec![vec![false; nn + 1]; tp + 1];
            dp[tp][nn] = true;
            for pi in (0..tp).rev() {
                for ni in (0..=nn).rev() {
                    dp[pi][ni] = match toks[pi] {
                        Tok::Lit(c) => ni < nn && n[ni] == c && dp[pi + 1][ni + 1],
                        Tok::Star => dp[pi + 1][ni] || (ni < nn && dp[pi][ni + 1]),
                        Tok::DosStar => {
                            let rest = &n[ni..];
                            let rest = rest.strip_suffix(&[dot]).unwrap_or(rest);
                            dp[pi + 1][nn] && !rest.contains(&dot)
                        }
                        Tok::DosQm => {
                            ((ni == nn || n[ni] == dot) && dp[pi + 1][ni])
                                || (ni < nn && n[ni] != dot && dp[pi + 1][ni + 1])
                        }
                        Tok::DosDot => {
                            (ni == nn && dp[pi + 1][ni])
                                || (ni < nn && n[ni] == dot && dp[pi + 1][ni + 1])
                        }
                    };
                }
            }
            dp[0][0]
        }
        fn all_strings(alphabet: &[char], max_len: usize) -> Vec<String> {
            let mut out = vec![String::new()];
            let mut cur = vec![String::new()];
            for _ in 0..max_len {
                cur = cur
                    .iter()
                    .flat_map(|s| alphabet.iter().map(move |c| format!("{s}{c}")))
                    .collect();
                out.extend(cur.iter().cloned());
            }
            out
        }
        for pattern in all_strings(&['a', '.', '*', '?'], 5) {
            for name in all_strings(&['a', 'b', '.'], 4) {
                assert_eq!(
                    wildcard_match(&pattern, &name),
                    reference(&pattern, &name),
                    "pattern {pattern:?} name {name:?}"
                );
            }
        }
    }

    /// File-vs-folder/symlink pins: `File.Exists` is false for a
    /// directory and for a broken symlink, and `Directory.GetFiles`
    /// returns files only — a wildcard matching only a directory
    /// (or a dangling link) is false, not an error and not true.
    #[test]
    fn file_exists_folder_and_broken_symlink_are_false() {
        let dir = std::env::temp_dir().join(format!("or-if-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub.txt")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("dangling.txt")).unwrap();

        for filename in [
            dir.join("sub.txt").display().to_string(),
            format!("{}\\*.txt", dir.display()),
            #[cfg(unix)]
            dir.join("dangling.txt").display().to_string(),
        ] {
            let c = IfFileExistsCommand { filename };
            assert_eq!(c.evaluate_result(), Ok(false), "{}", c.filename);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Existence is "the entry is there and is not a directory",
    /// not "it is a regular file": a socket (likewise a FIFO or a
    /// device node, e.g. another program's IPC socket or a serial
    /// device a macro waits on) exists, but `is_file` rejected it,
    /// so both the plain spelling and a wildcard matching only
    /// that entry silently took the ELSE branch. A directory and
    /// a dangling symlink stay `false` (pinned above).
    #[cfg(unix)]
    #[test]
    fn file_exists_socket_entry_is_true() {
        let dir = std::env::temp_dir().join(format!("or-if-socket-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("app.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::os::unix::fs::symlink(&socket, dir.join("link.sock")).unwrap();

        for filename in [
            socket.display().to_string(),
            dir.join("link.sock").display().to_string(),
            format!("{}/*.sock", dir.display()),
        ] {
            let c = IfFileExistsCommand { filename };
            assert_eq!(c.evaluate_result(), Ok(true), "{}", c.filename);
        }
        drop(_listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trailing separator (`file.txt/`, `file.txt/.`, the
    /// Windows-authored `sub\file.txt\`) names the same entry,
    /// but stat'ing it fails with ENOTDIR, which folded into the
    /// missing case — the ELSE branch for a file that exists
    /// (DELETE FILE already healed the spelling; this command
    /// did not). A real directory, a directory symlink, a
    /// dangling symlink and a missing path stay `false`; a
    /// socket entry stays `true`, like the plain spelling. The
    /// wildcard branch is untouched: a pattern with a trailing
    /// separator still errors like before instead of scanning.
    #[cfg(unix)]
    #[test]
    fn file_exists_heals_trailing_separator_spellings() {
        let dir = std::env::temp_dir().join(format!("or-if-trailsep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("file.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("sub").join("file.txt"), dir.join("filelink")).unwrap();
        std::os::unix::fs::symlink(dir.join("sub"), dir.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("dangling")).unwrap();
        let socket = dir.join("app.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        for (filename, expected) in [
            (format!("{}/sub/file.txt/", dir.display()), true),
            (format!("{}/sub/file.txt/.", dir.display()), true),
            (format!("{}\\\\sub\\\\file.txt\\\\", dir.display()), true),
            (format!("{}/filelink/", dir.display()), true),
            (format!("{}/app.sock/", dir.display()), true),
            // Directory spellings must not heal into file-true.
            (format!("{}/sub/", dir.display()), false),
            (format!("{}/sub/.", dir.display()), false),
            (format!("{}/dirlink/", dir.display()), false),
            (format!("{}/dangling/", dir.display()), false),
            (format!("{}/missing.txt/", dir.display()), false),
            // Wildcard branch unchanged.
            (format!("{}/sub/*.txt", dir.display()), true),
        ] {
            let c = IfFileExistsCommand { filename };
            assert_eq!(c.evaluate_result(), Ok(expected), "{}", c.filename);
        }
        let trailing_wildcard = IfFileExistsCommand {
            filename: format!("{}/sub/*.txt/", dir.display()),
        };
        assert!(
            trailing_wildcard.evaluate_result().is_err(),
            "wildcard pattern with a trailing separator keeps erroring"
        );
        drop(_listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plain (non-wildcard) path that cannot even be stat'ed for
    /// a reason other than "it is not there" (here: a symlink loop
    /// in a parent component) must be an evaluation error — the
    /// playback error message plus the ELSE branch — not a silent
    /// `false`: `is_file` folded that into the missing case, so the
    /// macro took the ELSE branch as if the file were absent, while
    /// the wildcard branch and COPY/DELETE FILE surface the same
    /// failure. Genuinely missing paths, and paths under a regular
    /// file, stay `false`.
    #[cfg(unix)]
    #[test]
    fn file_exists_unstatable_plain_path_errors() {
        let dir = std::env::temp_dir().join(format!("or-if-unstatable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
        std::fs::write(dir.join("plain"), b"x").unwrap();

        let looped = IfFileExistsCommand {
            filename: dir.join("loop").join("file.txt").display().to_string(),
        };
        assert!(
            looped.evaluate_result().is_err(),
            "IF FILE EXISTS through a symlink loop must error"
        );

        for filename in [
            dir.join("missing.txt").display().to_string(),
            dir.join("plain").join("file.txt").display().to_string(),
        ] {
            let c = IfFileExistsCommand { filename };
            assert_eq!(c.evaluate_result(), Ok(false), "{}", c.filename);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wildcard spelling of the same check must surface the
    /// same failure: a matching entry that cannot be stat'ed (here
    /// a symlink loop; a readable-but-not-searchable directory is
    /// the same class) folded into `false` via `is_file`, so
    /// `dir/*.txt` silently took the ELSE branch while the plain
    /// `dir/loop.txt` reported the error. A matching regular file
    /// still proves existence despite the broken entry, and a
    /// broken entry whose name does not match must not fail the
    /// check at all.
    #[cfg(unix)]
    #[test]
    fn file_exists_unstatable_wildcard_match_errors() {
        let dir =
            std::env::temp_dir().join(format!("or-if-wild-unstatable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("loop.txt", dir.join("loop.txt")).unwrap();
        std::os::unix::fs::symlink("loop.log", dir.join("loop.log")).unwrap();

        let c = IfFileExistsCommand {
            filename: format!("{}/*.txt", dir.display()),
        };
        assert!(
            c.evaluate_result().is_err(),
            "IF FILE EXISTS wildcard over a symlink loop must error"
        );

        // Non-matching broken entry only: plain `false`, no error.
        let c = IfFileExistsCommand {
            filename: format!("{}/*.md", dir.display()),
        };
        assert_eq!(c.evaluate_result(), Ok(false));

        // A real matching file proves existence; the broken entry
        // alongside it does not turn the answer into an error.
        std::fs::write(dir.join("real.txt"), b"x").unwrap();
        let c = IfFileExistsCommand {
            filename: format!("{}/*.txt", dir.display()),
        };
        assert_eq!(c.evaluate_result(), Ok(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stop landing during a wildcard scan must abandon the
    /// scan instead of enumerating (and stat'ing matching
    /// entries in) the whole directory first: the entry check in
    /// `process` cannot help once the scan has started, so on a
    /// huge or slow directory the stop hotkey appeared dead
    /// until the scan finished. The scan below would otherwise
    /// end in the unstatable-match error; once the stop flag
    /// flips mid-scan it must return promptly with no verdict
    /// error for `process` to report (it re-checks the flag and
    /// applies no branch jump).
    #[cfg(unix)]
    #[test]
    fn file_exists_wildcard_scan_abandons_on_stop() {
        let dir = std::env::temp_dir().join(format!("or-if-wild-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("loop.txt", dir.join("loop.txt")).unwrap();
        for i in 0..8 {
            std::fs::write(dir.join(format!("filler{i}.log")), b"x").unwrap();
        }
        let c = IfFileExistsCommand {
            filename: format!("{}/*.txt", dir.display()),
        };
        // Unstopped, the scan runs to completion and surfaces
        // the unstatable match.
        assert!(c.evaluate_result().is_err());
        // Stopped after the first poll: the scan abandons
        // before reaching its error verdict, whatever order
        // `read_dir` yields the entries in.
        let polls = std::cell::Cell::new(0usize);
        let stopped_mid_scan = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        assert_eq!(
            c.evaluate_result_stoppable(&stopped_mid_scan),
            Ok(false),
            "stop during the wildcard scan must abandon it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unevaluatable check must name the path it failed on: the
    /// playback error dialog shows only the command name plus this
    /// message, so a bare OS error ("No such file or directory")
    /// left a macro with several IF FILE EXISTS commands with no
    /// way to tell which one failed, or on what.
    #[test]
    fn file_exists_errors_name_the_path() {
        let dir = std::env::temp_dir().join(format!("or-if-errpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Wildcard over a missing directory.
        let missing = format!("{}/gone/*.txt", dir.display());
        let err = IfFileExistsCommand {
            filename: missing.clone(),
        }
        .evaluate_result()
        .unwrap_err();
        assert!(err.contains(&missing), "{err}");

        // Bare wildcard: no directory part to scan.
        let err = IfFileExistsCommand {
            filename: "*.txt".into(),
        }
        .evaluate_result()
        .unwrap_err();
        assert!(err.contains("*.txt"), "{err}");

        #[cfg(unix)]
        {
            // Plain path through a symlink loop.
            std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
            let looped = dir.join("loop").join("file.txt").display().to_string();
            let err = IfFileExistsCommand {
                filename: looped.clone(),
            }
            .evaluate_result()
            .unwrap_err();
            assert!(err.contains(&looped), "{err}");

            // Wildcard whose only match cannot be stat'ed.
            std::os::unix::fs::symlink("spin.txt", dir.join("spin.txt")).unwrap();
            let err = IfFileExistsCommand {
                filename: format!("{}/*.txt", dir.display()),
            }
            .evaluate_result()
            .unwrap_err();
            assert!(err.contains("spin.txt"), "{err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Unevaluatable IF conditions must take the ELSE branch (with an
    /// error message), never panic into the engine's catch_unwind —
    /// that continues at the NEXT command, i.e. inside the IF body as
    /// if the condition were true. Same rule as IF ITERATION MOD 0.
    #[test]
    fn unevaluatable_if_conditions_take_else_branch() {
        let commands = if_layout(); // [IF, ELSE, ENDIF]; else = Some(1)
        let labels = HashMap::new();
        let settings = Settings::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            confirm: false,
        };

        // IF FILE EXISTS with a bare wildcard (empty directory part).
        let host = MockHost::default();
        let mut repeaters = Vec::new();
        let mut c = IfFileExistsCommand {
            filename: "*.txt".into(),
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        // IF WINDOW IN FOCUS with a regex invalid in .NET too.
        let host = MockHost {
            fg_title: Some("Notepad".into()),
            ..Default::default()
        };
        let mut repeaters = Vec::new();
        let mut c = IfWindowInFocusCommand {
            window_name: "[".into(),
            treat_as_regex: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));

        // IF PROCESS EXISTS with a regex invalid in .NET too.
        let host = MockHost {
            process_invalid_regex: true,
            ..Default::default()
        };
        let mut repeaters = Vec::new();
        let mut c = IfProcessExistsCommand {
            process_name: "[".into(),
            treat_as_regex: true,
        };
        let parts = base_parts(
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(run(0, parts, |cx| c.process(cx)), Some(1));
        // Playback goes through the GUI-warning variant, not the
        // btnTest checked one (unsupported patterns queue warn-once
        // there instead of logging stderr-only).
        assert_eq!(*host.process_playback_calls.lock().unwrap(), 1);
    }

    #[test]
    fn if_process_exists_blank_name_matches_nothing() {
        // A blank name (hand-edited file; the edit dialog rejects
        // it, ".exe" alone included) strips to the
        // empty pattern in the backend matcher, and the empty
        // pattern matches EVERY running process — so the gated
        // body ran unconditionally. Like IF WINDOW IN FOCUS /
        // EXISTS with a blank caption, it must match nothing and
        // take the ELSE branch, without enumerating processes.
        // The mock host reports a match for any name it is asked
        // about, standing in for that match-all backend result.
        let commands = if_layout();
        let labels = HashMap::new();
        let settings = Settings::default();
        for name in ["", "   ", ".exe", "..exe", "\u{AD}"] {
            for treat_as_regex in [false, true] {
                let host = MockHost {
                    process_exists: true,
                    ..Default::default()
                };
                let mut playback = MockPlayback {
                    stopped: AtomicBool::new(false),
                    confirm: false,
                };
                let mut repeaters = Vec::new();
                let mut c = IfProcessExistsCommand {
                    process_name: name.into(),
                    treat_as_regex,
                };
                assert!(!c.eval_condition(&host), "name {name:?}");
                assert_eq!(
                    c.eval_condition_checked(&host),
                    Some(false),
                    "name {name:?}"
                );
                let parts = base_parts(
                    &commands,
                    &labels,
                    &mut repeaters,
                    &host,
                    &mut playback,
                    &settings,
                );
                assert_eq!(
                    run(0, parts, |cx| c.process(cx)),
                    Some(1),
                    "name {name:?} regex={treat_as_regex}"
                );
                assert_eq!(*host.process_playback_calls.lock().unwrap(), 0);
            }
        }
        // Explicit match-any spellings keep working.
        for (name, treat_as_regex) in [("*", false), (".*", true)] {
            let host = MockHost {
                process_exists: true,
                ..Default::default()
            };
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                confirm: false,
            };
            let mut repeaters = Vec::new();
            let mut c = IfProcessExistsCommand {
                process_name: name.into(),
                treat_as_regex,
            };
            assert!(c.eval_condition(&host), "name {name:?}");
            let parts = base_parts(
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(run(0, parts, |cx| c.process(cx)), None, "name {name:?}");
        }
    }
}
