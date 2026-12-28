//! Port of `MacroCommandsCollection`: the
//! ordered command list plus the LABEL name -> index map, PLAY MACRO
//! inlining with `#ext<N>` suffixes and the `ImportedCommandsCounter`
//! bookkeeping used for `LastCmdPlayed` reporting.
//!
//! Deviations from the specified, all in the direction of keeping the index-based
//! label map consistent (the specified stores `LabelCommand` object references whose
//! `CommandIndex` field is bumped on insert):
//! - `insert_at` does NOT register a LABEL (faithful — `InsertAt` never
//!   touches `LabelCommands`), but it does shift existing label indices.
//! - `remove_at`/`remove_range`/`clear` keep `label_commands` in sync; the
//!   C# leaves stale entries behind.
//! - `clear` also resets the label map and `ImportedCommandsCounter`.
//!
//! `RepeatersStack` is NOT stored here: it lives on `CommandContext`
//! (`ctx.repeaters`) for the duration of one playback, matching the Rust
//! split where the collection only owns the command list.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::command::SharedCommand;

/// Verbatim implementation of the specified duplicate-label warning
/// (`MacroCommandsCollection.Add` -> `Host.ShowMessage`).
pub const DUP_LABEL_WARNING: &str = "Warning!\nMultiple LABELS with the same name detected in your macro.\nThis may cause incorrect playback when using GOTO commands.";

/// The duplicate-LABEL warning for one collection build, coalesced:
/// `add` fires the warning once per duplicate LABEL, so a macro with
/// thousands of duplicates would otherwise queue thousands of
/// identical modal dialogs (or stdout lines) before playback could
/// proceed. Surfaces count the firings during the build and show
/// this single text instead — the exact warning for one duplicate,
/// the warning plus the count for more, nothing for none.
pub fn duplicate_label_warning_text(count: u64) -> Option<String> {
    match count {
        0 => None,
        1 => Some(DUP_LABEL_WARNING.to_string()),
        n => Some(format!(
            "{DUP_LABEL_WARNING}\n({n} duplicate LABELs in this macro.)"
        )),
    }
}

/// Parses an `.mcr` file into commands — the Rust counterpart of
/// `MacroCommand.ReadCommandsFromFile` + `PlayMacroCommand.GetCommandsCollection`.
///
/// Implementations must mirror the specified leniency: a missing/unreadable
/// file yields zero commands, never an error — the C# returns an empty
/// list for `!File.Exists`. A file that exists but contains a malformed
/// line also yields zero commands: `ReadCommandsFromFile` throws on the
/// first bad line and the whole child contributes nothing.
///
/// Production wiring passes `|text| mcr::parse_commands(text)
/// .unwrap_or_default()` — strict all-or-nothing parse, one bad line
/// empties the whole file (`parse_commands_lossy` exists for callers
/// that want the valid prefix instead).
pub trait MacroFileParser: Send + Sync {
    fn parse_file(&self, path: &Path) -> Vec<SharedCommand>;
}

/// `MacroFileParser` that reads the file itself and delegates line
/// parsing to an injected function — keeps `collection` independent of
/// the `mcr` module. The path arrives already resolved by the
/// collection (see `resolve_play_macro_path`): a relative PLAY MACRO
/// path anchors to the containing macro's folder when that file
/// exists there, and otherwise resolves against the process CWD
/// exactly like `File.Exists`/`File.ReadLines`.
pub struct FileMacroParser<F> {
    parse_commands: F,
}

impl<F> FileMacroParser<F> {
    pub fn new(parse_commands: F) -> Self {
        Self { parse_commands }
    }
}

impl<F> MacroFileParser for FileMacroParser<F>
where
    F: Fn(&str) -> Vec<SharedCommand> + Send + Sync,
{
    fn parse_file(&self, path: &Path) -> Vec<SharedCommand> {
        // File.Exists gate + ReadLines; any IO error -> empty list.
        // `read_text_csharp_path` mirrors `File.OpenText` BOM sniffing
        // + UTF-8 lossy decode — invalid bytes never fail the read,
        // and the path stays verbatim so a child beside a parent in
        // a non-UTF-8 folder is the file actually read.
        match crate::mcr::read_text_csharp_path(path) {
            Ok(text) => (self.parse_commands)(&text),
            Err(_) => Vec::new(),
        }
    }
}

/// Build a playback collection (PLAY MACRO inlining enabled) over
/// `commands` using the standard strict `.mcr` parser — the headless/CLI
/// equivalent of `PrepareCollectionForPlayback` + the collection ctor.
pub fn playback_collection(commands: Vec<SharedCommand>) -> MacroCommandsCollection {
    playback_collection_anchored(commands, None)
}

/// [`playback_collection`] for a macro loaded from `anchor_file`:
/// relative PLAY MACRO paths resolve against that file's folder
/// first (falling back to the process CWD), so a parent macro and its
/// children can live together in one folder and play from any
/// working directory. `None` (unsaved document, payload text) keeps
/// the plain CWD resolution.
pub fn playback_collection_anchored(
    commands: Vec<SharedCommand>,
    anchor_file: Option<&Path>,
) -> MacroCommandsCollection {
    let mut c = MacroCommandsCollection::new();
    c.set_play_macro_anchor_file(anchor_file);
    c.set_parser(FileMacroParser::new(|text: &str| {
        crate::mcr::parse_commands(text).unwrap_or_default()
    }));
    // Headless/CLI surface: warnings go to stdout like
    // `HeadlessHost::show_message` (`Console.WriteLine`) instead of
    // being dropped for want of a handler. Duplicate-LABEL firings
    // are counted and printed once (see
    // `duplicate_label_warning_text`) so a macro with thousands of
    // duplicates does not flood the console; other warnings (PLAY
    // MACRO truncation, already capped to one per build) print as
    // they fire.
    let dup_warnings = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let dup_counter = std::sync::Arc::clone(&dup_warnings);
    c.set_message_handler(move |msg| {
        if msg == DUP_LABEL_WARNING {
            dup_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        } else {
            crate::out_line!("{msg}");
        }
    });
    for command in commands {
        c.add(command);
    }
    if let Some(text) =
        duplicate_label_warning_text(dup_warnings.load(std::sync::atomic::Ordering::SeqCst))
    {
        crate::out_line!("{text}");
    }
    c
}

/// Duplicate-LABEL warning sink — replaces `Host?.ShowMessage`.
type MessageHandler = Arc<dyn Fn(&str) + Send + Sync>;

/// Ordered store of commands — implementation of `MacroCommandsCollection : CollectionBase`.
///
/// `Send + Sync`: commands are `Arc<Mutex<dyn MacroCommand>>` and the
/// message handler is `Send + Sync`, so the collection can be shared between
/// the UI thread (editing) and the playback worker like the specified `PlayList`.
pub struct MacroCommandsCollection {
    commands: Vec<SharedCommand>,
    /// LABEL name -> command index (`LabelCommands`, which maps to the
    /// `LabelCommand` object; indices are kept in sync by add/insert/remove).
    label_commands: HashMap<String, usize>,
    /// `ImportedCommandsCounter` — total commands inlined via PLAY MACRO.
    imported_commands_counter: usize,
    /// Per-row companion to `imported_commands_counter`: `true` for
    /// rows inlined from a PLAY MACRO child, `false` for top-level
    /// (document) rows. Parallel to `commands`; every mutation
    /// keeps the two in sync. `last_cmd_played` needs the imported
    /// rows BEFORE the stop point, not the total — subtracting the
    /// total also subtracted children of PLAY MACRO rows the run
    /// never reached, pushing the selection restore to 0/negative
    /// (no restore) when aborting between two PLAY MACROs.
    imported_rows: Vec<bool>,
    /// `_nestedPlayMacroCounter` — `#ext<N>` suffix serial number.
    nested_play_macro_counter: usize,
    parser: Option<Arc<dyn MacroFileParser>>,
    /// Replaces `Host?.ShowMessage` for the duplicate-LABEL warning.
    /// Wire e.g. `move |msg| playback_host.show_message(msg)`.
    message_handler: Option<MessageHandler>,
    /// Whether `add` inlines PLAY MACRO children. `true` matches the specified
    /// `MacroCommandsCollection` — which only ever exists as the per-play
    /// playback collection built by `PrepareCollectionForPlayback`. The
    /// document model (`listCommands.Items`, one row per command) must
    /// keep PLAY MACRO as a single row, so the app sets this `false`.
    inline_play_macro: bool,
    /// Whether the PLAY MACRO truncation warning (cycle / depth cap /
    /// command budget) already fired for this collection — it fires at
    /// most once per build, however many rows were truncated.
    play_macro_truncation_warned: bool,
    /// Whether the PLAY MACRO stored-NUL-path warning already fired
    /// for this collection. Deliberately separate from
    /// `play_macro_truncation_warned`: a truncation warning about one
    /// row must not swallow the NUL refusal for another (that child
    /// inlines nothing, and without its own warning the user gets no
    /// explanation at all), nor vice versa.
    play_macro_nul_warned: bool,
    /// Folder relative PLAY MACRO paths anchor to — the containing
    /// macro file's directory, when the surface that built this
    /// collection knows it (document file, launcher entry, `--play`
    /// file, compiled exe). `None` = resolve against the process CWD
    /// only. A nested PLAY MACRO re-anchors to the child file's own
    /// folder during expansion, whatever this holds.
    play_macro_base_dir: Option<PathBuf>,
    /// Canonicalised containing macro file, when the surface named
    /// one and it exists — seeds the PLAY MACRO cycle guard's
    /// import stack in `add`, so a macro playing itself (or a
    /// child playing the top-level macro back) truncates at the
    /// row that closes the cycle instead of inlining the
    /// top-level body a second time. `None` when no file was
    /// named (unsaved document, payload text) or it cannot be
    /// canonicalised (deleted since load): a PLAY MACRO naming
    /// that same missing file then keeps the silent
    /// optional-child behaviour.
    play_macro_anchor_key: Option<PathBuf>,
}

impl Default for MacroCommandsCollection {
    fn default() -> Self {
        Self::new()
    }
}

impl MacroCommandsCollection {
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
            label_commands: HashMap::new(),
            imported_commands_counter: 0,
            imported_rows: Vec::new(),
            nested_play_macro_counter: 0,
            parser: None,
            message_handler: None,
            inline_play_macro: true,
            play_macro_truncation_warned: false,
            play_macro_nul_warned: false,
            play_macro_base_dir: None,
            play_macro_anchor_key: None,
        }
    }

    /// Inject the `.mcr` file parser used by PLAY MACRO inlining. Without one
    /// a PLAY MACRO behaves like a missing file (command kept, nothing
    /// inlined) — matching the specified `File.Exists == false` path.
    pub fn set_parser(&mut self, parser: impl MacroFileParser + 'static) {
        self.parser = Some(Arc::new(parser));
    }

    /// Document-model mode: `add` keeps PLAY MACRO as a single command —
    /// the specified `listCommands` ListView never inlines; only the playback
    /// collection built per play does. Defaults to `true` (C# collection
    /// semantics); the app document sets `false`.
    pub fn set_inline_play_macro(&mut self, inline: bool) {
        self.inline_play_macro = inline;
    }

    /// Anchor relative PLAY MACRO paths to `dir` (the containing
    /// macro's folder), with the process CWD as fallback when no such
    /// file exists there — macros that rely on CWD resolution keep
    /// working, and a child sitting beside its parent is found even
    /// when the app was launched from elsewhere. `None` restores
    /// CWD-only resolution (unsaved document).
    pub fn set_play_macro_base_dir(&mut self, dir: Option<PathBuf>) {
        self.play_macro_base_dir = dir;
        // A folder alone names no top-level file, so it seeds no
        // cycle-guard entry.
        self.play_macro_anchor_key = None;
    }

    /// [`Self::set_play_macro_base_dir`] from the containing macro
    /// file's path. A bare file name (no folder part) anchors
    /// nowhere: its folder IS the CWD, which the fallback already
    /// covers. The file itself is also remembered (canonicalised,
    /// when it exists) as the cycle guard's seed — see
    /// `play_macro_anchor_key`.
    pub fn set_play_macro_anchor_file(&mut self, file: Option<&Path>) {
        self.play_macro_base_dir = file
            .and_then(|f| f.parent())
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf);
        self.play_macro_anchor_key = file.and_then(|f| std::fs::canonicalize(f).ok());
    }

    /// `new MacroCommandsCollection(playbackForm, cmds)` —
    /// `PrepareCollectionForPlayback` + the `IEnumerable<MacroCommand>`
    /// ctor: a FRESH collection (inlining enabled, own `#ext` counter)
    /// that `Add`s each command, recursively expanding PLAY MACRO files.
    /// Shares this collection's file parser and message handler.
    pub fn playback_collection(&self, commands: &[SharedCommand]) -> MacroCommandsCollection {
        let mut c = MacroCommandsCollection::new();
        c.parser = self.parser.clone();
        c.message_handler = self.message_handler.clone();
        c.play_macro_base_dir = self.play_macro_base_dir.clone();
        c.play_macro_anchor_key = self.play_macro_anchor_key.clone();
        for command in commands {
            c.add(command.clone());
        }
        c
    }

    /// [`Self::playback_collection`] with the warning handler attached
    /// BEFORE the `add`s — the duplicate-LABEL warning fires inside
    /// `add`, so a handler set on the returned collection afterwards
    /// would never see it.
    pub fn playback_collection_with_message_handler(
        &self,
        commands: &[SharedCommand],
        handler: impl Fn(&str) + Send + Sync + 'static,
    ) -> MacroCommandsCollection {
        let mut c = MacroCommandsCollection::new();
        c.parser = self.parser.clone();
        c.play_macro_base_dir = self.play_macro_base_dir.clone();
        c.play_macro_anchor_key = self.play_macro_anchor_key.clone();
        c.set_message_handler(handler);
        for command in commands {
            c.add(command.clone());
        }
        c
    }

    /// Handler for user-facing warnings (duplicate LABEL names). C# calls
    /// `Host?.ShowMessage`; `None` drops the warning like a null host.
    pub fn set_message_handler(&mut self, handler: impl Fn(&str) + Send + Sync + 'static) {
        self.message_handler = Some(Arc::new(handler));
    }

    // ---------- mutation ----------

    /// Port of `Add(MacroCommand)`: appends the command, registers LABELs and
    /// recursively inlines PLAY MACRO files with `#ext<N>` suffixes.
    pub fn add(&mut self, command: SharedCommand) {
        let base_dir = self.play_macro_base_dir.clone();
        // Seed the import stack with the top-level macro file:
        // it is already being played, so a PLAY MACRO row naming
        // it (directly, or back from a child) is a cycle, not a
        // fresh child. Seeding per `add` keeps a later top-level
        // row playing the same child a fresh expansion.
        let mut import_stack: Vec<PathBuf> = self.play_macro_anchor_key.iter().cloned().collect();
        self.add_inner(command, 0, &mut import_stack, base_dir);
    }

    /// Recursion depth cap for PLAY MACRO inlining — the specified recurses
    /// unboundedly (and would overflow its own stack on a cyclic
    /// include); this implementation stops inlining past this depth instead of
    /// aborting the process (never-crash policy, see internal notes).
    const PLAY_MACRO_MAX_DEPTH: usize = 100;

    /// Total-command budget for PLAY MACRO inlining — depth alone does
    /// not bound the expansion: a branching include tree multiplies
    /// commands exponentially (2^depth), which OOM-aborts the process.
    /// Once `commands.len()` reaches this cap the PLAY MACRO command
    /// itself is still kept (same as the depth/cycle guards) but its
    /// file is no longer inlined. 100k is far above any real macro.
    const PLAY_MACRO_MAX_COMMANDS: usize = 100_000;

    fn add_inner(
        &mut self,
        command: SharedCommand,
        depth: usize,
        import_stack: &mut Vec<PathBuf>,
        base_dir: Option<PathBuf>,
    ) {
        let label_name = command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .label_name()
            .map(str::to_string);
        let play_macro_path = command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .play_macro_path();

        if let Some(name) = label_name {
            // `LabelCommands.Add` throws ArgumentException on a duplicate
            // key, caught and reported via ShowMessage; the FIRST label wins
            // (the dict entry is not overwritten).
            if self.label_commands.contains_key(&name) {
                if let Some(handler) = &self.message_handler {
                    handler(DUP_LABEL_WARNING);
                }
            } else {
                self.label_commands.insert(name, self.commands.len());
            }
        }

        self.commands.push(command);
        self.imported_rows.push(depth > 0);

        // The command was pushed above, so over-budget PLAY MACRO rows
        // are kept but never expanded — bounding total inlined commands.
        // Truncation by the cycle/depth/budget guards is reported once
        // through the message handler: the macro still plays, but the
        // user must not be left thinking the whole child ran. (A
        // missing/corrupt child stays silent — that leniency is the
        // specified behaviour, and optional-child macros rely on it.)
        if self.inline_play_macro {
            if let Some(path) = play_macro_path {
                // A NUL in the stored path (hand-edited file; the
                // edit dialog refuses it) can name no file on any
                // filesystem, so this is not the silent
                // optional-child case below: the child can never
                // run, however the macro is played. Report it
                // instead of inlining nothing silently — on its own
                // once-latch, so an earlier truncation warning in
                // this build cannot swallow it. The echoed path
                // spells the NUL out — a raw one would truncate
                // the warning itself at the first C-string
                // boundary it crosses.
                if path.contains('\0') {
                    self.warn_play_macro_nul_path(&path.replace('\0', "\\0"));
                    return;
                }
                if depth >= Self::PLAY_MACRO_MAX_DEPTH {
                    self.warn_play_macro_truncated(&path, "the nesting depth limit was reached");
                    return;
                }
                if self.commands.len() >= Self::PLAY_MACRO_MAX_COMMANDS {
                    self.warn_play_macro_truncated(
                        &path,
                        "the total inlined-command limit was reached",
                    );
                    return;
                }
                // Resolve the child path: anchored to the containing
                // macro's folder first, CWD fallback (see
                // `resolve_play_macro_path`). The resolved spelling
                // also keys the cycle guard, so the same file reached
                // via both spellings is one entry.
                let path = resolve_play_macro_path(&path, base_dir.as_deref());
                // Cycle guard: the specified recurses unboundedly and overflows
                // its own stack on a cyclic include; this implementation keeps the
                // PLAY MACRO command but skips inlining when the target
                // is already on the import stack (never-crash policy).
                let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if import_stack.iter().any(|p| p == &key) {
                    self.warn_play_macro_truncated(
                        &path.to_string_lossy(),
                        "it is already being played (a cycle)",
                    );
                    return;
                }
                // C#: GetCommandsCollection() (empty list when the file is
                // missing), then _nestedPlayMacroCounter++ unconditionally,
                // then suffix + Add each item + ImportedCommandsCounter++.
                let imported = self
                    .parser
                    .as_ref()
                    .map(|p| p.parse_file(&path))
                    .unwrap_or_default();
                self.nested_play_macro_counter += 1;
                // This expansion's identity for the label suffix
                // below: the counter value this PLAY MACRO claimed.
                // It is unique per expansion (the counter only ever
                // increments within a build), unlike the per-item
                // counter value, which an outer file's later rows
                // share with a nested file's rows.
                let expansion = self.nested_play_macro_counter;
                import_stack.push(key);
                for item in imported {
                    // The outer gate only checks once per PLAY MACRO — a
                    // single huge child file could otherwise overshoot the
                    // budget arbitrarily. Stop expanding mid-file too.
                    if self.commands.len() >= Self::PLAY_MACRO_MAX_COMMANDS {
                        self.warn_play_macro_truncated(
                            &path.to_string_lossy(),
                            "the total inlined-command limit was reached",
                        );
                        break;
                    }
                    // The counter is read per item INSIDE the loop:
                    // a nested PLAY MACRO earlier in this same file
                    // bumps the shared counter via its recursive
                    // `Add`, so later siblings get a higher `#ext<N>`
                    // (and a LABEL/GOTO pair split by the nested row
                    // can end up with DIFFERENT suffixes — a quirk we
                    // keep, pinned by
                    // `nested_play_macro_splits_label_goto_suffixes`).
                    //
                    // The plain `#ext<N>` spelling is authorable
                    // label text, though, so on its own it does not
                    // scope anything: a parent LABEL/GOTO literally
                    // named `inner#ext1` collided with the child's
                    // suffixed `inner` (jumping into the child, or
                    // shadowing / being shadowed by it), and an outer
                    // child's rows after a nested PLAY MACRO shared
                    // the grandchild's counter value, so a same-named
                    // label on both sides collided too. Two additions
                    // make the suffix collision-proof without
                    // changing which rows pair up:
                    // - `#<expansion>` — unique per PLAY MACRO
                    //   expansion, so rows from different files never
                    //   share a suffixed name even when their
                    //   per-item counter values coincide;
                    // - a trailing NUL — no authored label can end
                    //   with one (the loader strips trailing NULs at
                    //   line boundaries and the edit dialogs refuse
                    //   them), so no parent/sibling spelling can
                    //   ever match an imported name, and no imported
                    //   name can match an authored one.
                    let suffix = format!("#ext{}#{}\0", self.nested_play_macro_counter, expansion);
                    item.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .apply_import_suffix(&suffix);
                    // A nested relative PLAY MACRO anchors to THIS
                    // child's folder, not the top macro's and not
                    // the CWD: `sub/child.mcr` playing `grand.mcr`
                    // means `sub/grand.mcr`. A child found through
                    // the CWD fallback as a bare name has no folder
                    // part, so its children keep resolving against
                    // the CWD — the folder it was actually found in.
                    let child_base = path
                        .parent()
                        .filter(|d| !d.as_os_str().is_empty())
                        .map(Path::to_path_buf);
                    self.add_inner(item, depth + 1, import_stack, child_base);
                    self.imported_commands_counter += 1;
                }
                import_stack.pop();
            }
        }
    }
}

/// Resolve a PLAY MACRO path for reading.
///
/// A relative path first anchors to `base_dir` — the folder of the
/// macro file that contains the PLAY MACRO row — when a file exists
/// there: a parent and child kept together in one folder play
/// correctly no matter what working directory the app, scheduler or
/// compiled exe was launched from, and a same-named file in the CWD
/// no longer silently shadows the intended sibling. When no sibling
/// exists the path resolves against the process CWD exactly as
/// before, so macros authored around CWD resolution keep working.
/// Absolute paths (and Windows drive-relative / rooted spellings,
/// which name their own anchor) never re-anchor. A missing child in
/// both places returns the CWD spelling verbatim, preserving the
/// silent optional-child behaviour downstream.
fn resolve_play_macro_path(path: &str, base_dir: Option<&Path>) -> PathBuf {
    if let Some(base) = base_dir {
        if is_anchorable_relative(path) {
            // Same spelling leniency as the CWD resolution, in the
            // same order: literal first (a real backslash-named or
            // quote-named file beside the parent wins), then the
            // unquoted paste spelling, then its trailing-separator
            // heal (`child.mcr/`, `child.mcr/.` — the spelled form
            // stat's as ENOTDIR beside the parent just as it does
            // against the CWD, and healing before the separator
            // translation keeps a literal backslash-named file
            // spelled `sub\child.mcr/` ahead of its translated
            // sibling), then `\` -> `/` for a Windows-authored
            // `sub\child.mcr` on Unix and that spelling's heal
            // (`sub\child.mcr\`). Only a regular file anchors (see
            // below), so a directory spelling anchors nothing and
            // the CWD fallback decides.
            let unquoted = crate::macro_path::unquote_pasted_path(path);
            let mut spellings: Vec<std::borrow::Cow<'_, str>> =
                vec![std::borrow::Cow::Borrowed(path)];
            if unquoted != path {
                spellings.push(unquoted.clone());
            }
            let healed = crate::macro_path::heal_trailing_separator(&unquoted);
            if healed.len() != unquoted.len() {
                spellings.push(std::borrow::Cow::Owned(healed.to_string()));
            }
            #[cfg(not(windows))]
            if unquoted.contains('\\') {
                let translated = unquoted.replace('\\', "/");
                let healed = crate::macro_path::heal_trailing_separator(&translated);
                let healed = (healed.len() != translated.len()).then(|| healed.to_string());
                spellings.push(std::borrow::Cow::Owned(translated));
                if let Some(healed) = healed {
                    spellings.push(std::borrow::Cow::Owned(healed));
                }
            }
            let candidates: Vec<PathBuf> = spellings
                .iter()
                .map(|spelling| base.join(spelling.as_ref()))
                .collect();
            for candidate in candidates {
                // Verbatim `Path` throughout: a non-UTF-8 anchor
                // folder still names its sibling child, instead of
                // falling back to a same-named CWD file (or silently
                // dropping the child when the CWD has none). Only a
                // regular file anchors (following symlinks): a
                // directory, dangling link or device beside the
                // parent can never be read as a macro, so it must
                // not shadow a real child reachable from the CWD —
                // the fallback applies whenever no such *file*
                // exists beside the parent.
                if std::fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from(crate::macro_path::resolve_existing(path).into_owned())
}

/// True when `path` is a plain relative spelling that may anchor to
/// the containing macro's folder: no root/prefix component (absolute,
/// rooted and drive-relative spellings name their own anchor) and a
/// real file-name component (`` , `.` and `..` name no child file —
/// anchoring them would resolve to a directory).
fn is_anchorable_relative(path: &str) -> bool {
    let p = Path::new(path);
    if p.file_name().is_none() {
        return false;
    }
    !matches!(
        p.components().next(),
        Some(Component::RootDir) | Some(Component::Prefix(_))
    )
}

impl MacroCommandsCollection {
    /// Report a PLAY MACRO truncation (cycle / depth cap / command
    /// budget) through the message handler, at most once per
    /// collection build — a branching include tree could otherwise
    /// queue thousands of identical warnings.
    fn warn_play_macro_truncated(&mut self, path: &str, reason: &str) {
        if self.play_macro_truncation_warned {
            return;
        }
        self.play_macro_truncation_warned = true;
        if let Some(handler) = &self.message_handler {
            handler(&format!(
                "Warning!\nPLAY MACRO \"{path}\" was not fully expanded: {reason}.\n\
                 Playback continues without the truncated part."
            ));
        }
    }

    /// Report a PLAY MACRO row whose stored path contains a NUL,
    /// at most once per collection build and independently of the
    /// truncation warning (see `play_macro_nul_warned`). `path` is
    /// the already-escaped spelling (`\0` spelled out).
    fn warn_play_macro_nul_path(&mut self, path: &str) {
        if self.play_macro_nul_warned {
            return;
        }
        self.play_macro_nul_warned = true;
        if let Some(handler) = &self.message_handler {
            handler(&format!(
                "Warning!\nPLAY MACRO \"{path}\" was not fully expanded: \
                 its path contains a NUL character, so no such file can exist.\n\
                 Playback continues without the truncated part."
            ));
        }
    }

    /// Port of `InsertAt` minus the specified `CommandIndex` bookkeeping (indices
    /// live on `CommandContext`, not on commands). LABEL registration is
    /// intentionally skipped — faithful to the specified.
    pub fn insert_at(&mut self, index: usize, command: SharedCommand) {
        // Clamp like `insert_range_at`: a stale index past the end
        // (rows removed under a pending insert) appends instead of
        // panicking in `Vec::insert`.
        let index = index.min(self.commands.len());
        self.commands.insert(index, command);
        self.imported_rows.insert(index, false);
        for i in self.label_commands.values_mut() {
            if *i >= index {
                *i += 1;
            }
        }
    }

    /// Batched [`Self::insert_at`]: splice a whole run in at `index`
    /// (clamped to the end) and shift label indices ONCE. Repeated
    /// `insert_at` is O(n) per row (Vec memmove + full label-map scan),
    /// so pasting / undoing / importing / record-merging tens of
    /// thousands of rows into a large macro took seconds-to-minutes
    /// (measured: 50k rows into a 100k macro ≈ 15 s in a debug build).
    /// Like `insert_at`, inserted LABELs are NOT registered.
    pub fn insert_range_at(
        &mut self,
        index: usize,
        commands: impl IntoIterator<Item = SharedCommand>,
    ) {
        let index = index.min(self.commands.len());
        let new: Vec<SharedCommand> = commands.into_iter().collect();
        if new.is_empty() {
            return;
        }
        let count = new.len();
        for i in self.label_commands.values_mut() {
            if *i >= index {
                *i += count;
            }
        }
        self.commands.splice(index..index, new);
        self.imported_rows
            .splice(index..index, std::iter::repeat_n(false, count));
    }

    /// Batched [`Self::remove_at`] for an arbitrary index set
    /// (duplicates / out-of-range indices are ignored): one retain pass
    /// over the commands plus one label-map remap, instead of the
    /// O(n) memmove + label scan per row that made deleting a large
    /// selection quadratic.
    pub fn remove_indices(&mut self, indices: &[usize]) {
        let mut removed: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&i| i < self.commands.len())
            .collect();
        removed.sort_unstable();
        removed.dedup();
        if removed.is_empty() {
            return;
        }
        let (mut pos, mut next) = (0usize, 0usize);
        self.commands.retain(|_| {
            let keep = removed.get(next) != Some(&pos);
            if !keep {
                next += 1;
            }
            pos += 1;
            keep
        });
        let (mut pos, mut next) = (0usize, 0usize);
        self.imported_rows.retain(|_| {
            let keep = removed.get(next) != Some(&pos);
            if !keep {
                next += 1;
            }
            pos += 1;
            keep
        });
        let mut dropped_labels = Vec::new();
        self.label_commands.retain(|name, i| {
            if removed.binary_search(i).is_ok() {
                dropped_labels.push(name.clone());
                return false;
            }
            *i -= removed.partition_point(|&r| r < *i);
            true
        });
        self.promote_shadow_labels(dropped_labels);
    }

    /// After registered LABEL rows are removed, a remaining LABEL row
    /// with the same name (a duplicate that lost the first-wins race
    /// in `add`, so it was never registered) becomes the GOTO target
    /// instead of the name vanishing from the map while a LABEL row
    /// for it still exists. One pass over the survivors, however many
    /// names were dropped. Labels inserted via `insert_at` under a
    /// DIFFERENT name stay unregistered, as before.
    fn promote_shadow_labels(&mut self, dropped: Vec<String>) {
        if dropped.is_empty() {
            return;
        }
        let mut wanted: std::collections::HashSet<&str> =
            dropped.iter().map(String::as_str).collect();
        for (index, command) in self.commands.iter().enumerate() {
            if wanted.is_empty() {
                break;
            }
            let name = command
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .label_name()
                .map(str::to_string);
            if let Some(name) = name {
                if wanted.remove(name.as_str()) {
                    self.label_commands.insert(name, index);
                }
            }
        }
    }

    /// `CollectionBase.RemoveAt` equivalent, keeping the label map in sync
    /// (the specified leaves stale `LabelCommands` entries — see module docs).
    pub fn remove_at(&mut self, index: usize) {
        // Out-of-range is a no-op, matching `remove_indices` /
        // `remove_range` — a stale index must not panic the caller.
        if index >= self.commands.len() {
            return;
        }
        self.commands.remove(index);
        self.imported_rows.remove(index);
        let mut dropped_labels = Vec::new();
        self.label_commands.retain(|name, i| {
            if *i == index {
                dropped_labels.push(name.clone());
                return false;
            }
            if *i > index {
                *i -= 1;
            }
            true
        });
        self.promote_shadow_labels(dropped_labels);
    }

    /// Remove `start..end`, keeping the label map in sync.
    pub fn remove_range(&mut self, start: usize, end: usize) {
        let end = end.min(self.commands.len());
        if start >= end {
            return;
        }
        let removed = end - start;
        self.commands.drain(start..end);
        self.imported_rows.drain(start..end);
        let mut dropped_labels = Vec::new();
        self.label_commands.retain(|name, i| {
            if *i >= start && *i < end {
                dropped_labels.push(name.clone());
                return false;
            }
            if *i >= end {
                *i -= removed;
            }
            true
        });
        self.promote_shadow_labels(dropped_labels);
    }

    /// `Clear` equivalent. Also resets the label map and import counters —
    /// the specified leaves them stale, which only "works" because callers build a
    /// fresh collection per macro.
    pub fn clear(&mut self) {
        self.commands.clear();
        self.imported_rows.clear();
        self.label_commands.clear();
        self.imported_commands_counter = 0;
        self.nested_play_macro_counter = 0;
        self.play_macro_truncation_warned = false;
        self.play_macro_nul_warned = false;
    }

    // ---------- read access ----------

    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// The raw command list — pass to `CommandContext::commands` during
    /// playback and for `ProgressChanged` totals (`len()`).
    pub fn commands(&self) -> &[SharedCommand] {
        &self.commands
    }

    pub fn get(&self, index: usize) -> Option<&SharedCommand> {
        self.commands.get(index)
    }

    /// Live index of `command` by `Arc` identity — the Rust equivalent of
    /// reading `ListViewItem.Index` after earlier drag-drop mutations.
    pub fn position_of(&self, command: &SharedCommand) -> Option<usize> {
        self.commands.iter().position(|c| Arc::ptr_eq(c, command))
    }

    /// LABEL name -> command index (`LabelCommands[name].CommandIndex`).
    pub fn label_commands(&self) -> &HashMap<String, usize> {
        &self.label_commands
    }

    pub fn label_index(&self, name: &str) -> Option<usize> {
        self.label_commands.get(name).copied()
    }

    /// `ImportedCommandsCounter`.
    pub fn imported_commands_counter(&self) -> usize {
        self.imported_commands_counter
    }

    /// Per-row imported flags, parallel to `commands()` — `true`
    /// for rows inlined from a PLAY MACRO child. The playback
    /// snapshot carries this so `last_cmd_played` can subtract
    /// only the imported rows before the stop point.
    pub fn imported_rows(&self) -> &[bool] {
        &self.imported_rows
    }

    /// Document rows played when the flat playback position is
    /// `curr_index` — `curr_index` minus the PLAY MACRO rows
    /// inlined before it. The specified formula subtracts the
    /// TOTAL `ImportedCommandsCounter`, which also subtracts
    /// children of PLAY MACRO rows after the stop point: aborting
    /// between two PLAY MACROs (or inside the first child) made
    /// the result 0/negative and the selection restore
    /// (`startIdx + lastCmdPlayed - 1`) landed nowhere instead of
    /// on the row playback stopped at. Stopping inside a child
    /// reports the PLAY MACRO row itself as the last document row.
    pub fn last_cmd_played(&self, curr_index: usize) -> isize {
        let curr = curr_index.min(self.commands.len());
        let imported_before = self.imported_rows[..curr]
            .iter()
            .filter(|&&imported| imported)
            .count();
        (curr - imported_before) as isize
    }

    // ---------- play-special slices (MainForm ReplaySelection/FromCursor/ToCursor) ----------

    /// `PlaySelection`: the selected rows as a command list. C# uses the
    /// selected indices in list order; out-of-range indices are skipped.
    pub fn select(&self, indices: &[usize]) -> Vec<SharedCommand> {
        indices
            .iter()
            .filter_map(|&i| self.commands.get(i).cloned())
            .collect()
    }

    /// `PlayFromCursor`: `commands.Skip(start)` — everything from `start`
    /// (first selected index, or 1 when nothing is selected) to the end.
    pub fn skip(&self, start: usize) -> Vec<SharedCommand> {
        self.commands.iter().skip(start).cloned().collect()
    }

    /// `PlayToCursor`: the specified does `commands.Take(end + 1)` where `end` is
    /// the first selected index (or `Count - 1` when nothing is selected) —
    /// i.e. everything from the start through the cursor INCLUSIVE. Pass
    /// that cursor index here.
    pub fn take(&self, cursor_index: usize) -> Vec<SharedCommand> {
        self.commands
            .iter()
            .take(cursor_index.saturating_add(1))
            .cloned()
            .collect()
    }

    /// Single command at the cursor for `PlayAtCursorStep`
    /// (`ReplayCurrent`/`PlaybackModes.Current`).
    pub fn at_cursor(&self, index: usize) -> Vec<SharedCommand> {
        self.commands.get(index).cloned().into_iter().collect()
    }

    // ---------- serialization ----------

    /// File-save serialization: every command's `to_line()` + `'\n'`
    /// (C# writes `ToString()` per line). The compiled-exe trailer is a
    /// separate app-compile-exe bead — not handled here.
    pub fn to_lines(&self) -> String {
        let mut out = String::new();
        for cmd in &self.commands {
            // Recover a poisoned lock like the playback engine —
            // skipping would silently drop the command from output.
            let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            out.push_str(&c.to_line());
            out.push('\n');
        }
        out
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::MacroCommand;
    use crate::commands::flow::{CommentCommand, GotoCommand, LabelCommand, PlayMacroCommand};
    use std::collections::HashMap as StdHashMap;
    use std::sync::Mutex;

    struct Stub;

    impl MacroCommand for Stub {
        fn process(&mut self, _ctx: &mut crate::command::CommandContext) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "STUB"
        }
        fn to_line(&self) -> String {
            "STUB".to_string()
        }
    }

    fn stub() -> SharedCommand {
        Arc::new(Mutex::new(Stub))
    }

    fn label(name: &str) -> SharedCommand {
        Arc::new(Mutex::new(LabelCommand {
            label_name: name.to_string(),
        }))
    }

    fn comment(text: &str) -> SharedCommand {
        Arc::new(Mutex::new(CommentCommand {
            text: text.to_string(),
        }))
    }

    fn goto(name: &str) -> SharedCommand {
        Arc::new(Mutex::new(GotoCommand {
            label_name: name.to_string(),
        }))
    }

    fn play(path: &str) -> SharedCommand {
        Arc::new(Mutex::new(PlayMacroCommand {
            filename: path.to_string(),
        }))
    }

    /// Parser returning canned command lists keyed by path (missing path ->
    /// empty, like `File.Exists == false`).
    struct MapParser {
        files: StdHashMap<String, Vec<SharedCommand>>,
    }

    impl MacroFileParser for MapParser {
        fn parse_file(&self, path: &Path) -> Vec<SharedCommand> {
            self.files
                .get(path.to_str().unwrap_or_default())
                .cloned()
                .unwrap_or_default()
        }
    }

    fn parser(files: &[(&str, Vec<SharedCommand>)]) -> MapParser {
        MapParser {
            files: files
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        }
    }

    fn to_line_of(c: &MacroCommandsCollection, i: usize) -> String {
        c.get(i).unwrap().lock().unwrap().to_line()
    }

    #[test]
    fn label_commands_index_built_on_add() {
        let mut c = MacroCommandsCollection::new();
        c.add(stub());
        c.add(label("start"));
        c.add(stub());
        c.add(label("end"));
        assert_eq!(c.len(), 4);
        assert_eq!(c.label_index("start"), Some(1));
        assert_eq!(c.label_index("end"), Some(3));
        assert_eq!(c.label_index("nope"), None);
        assert_eq!(c.label_commands().len(), 2);
    }

    #[test]
    fn duplicate_label_warns_and_first_wins() {
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = MacroCommandsCollection::new();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.add(label("dup"));
        c.add(stub());
        c.add(label("dup"));
        assert_eq!(c.label_index("dup"), Some(0));
        let w = warnings.lock().unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0], DUP_LABEL_WARNING);
    }

    #[test]
    fn duplicate_label_warning_text_coalesces_by_count() {
        assert_eq!(duplicate_label_warning_text(0), None);
        assert_eq!(
            duplicate_label_warning_text(1).as_deref(),
            Some(DUP_LABEL_WARNING)
        );
        let many = duplicate_label_warning_text(49).unwrap();
        assert!(many.starts_with(DUP_LABEL_WARNING), "{many}");
        assert!(
            many.contains("(49 duplicate LABELs in this macro.)"),
            "{many}"
        );
    }

    #[test]
    fn play_macro_inlines_with_ext_suffix() {
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[(
            "child.mcr",
            vec![
                label("inner"),
                goto("inner"),
                Arc::new(Mutex::new(CommentCommand {
                    text: "hi".to_string(),
                })),
            ],
        )]));
        c.add(label("top"));
        c.add(play("child.mcr"));
        c.add(stub());

        // 0 LABEL top, 1 PLAY MACRO, 2 LABEL inner#ext1, 3 GOTO inner#ext1,
        // 4 COMMENT, 5 STUB.
        assert_eq!(c.len(), 6);
        assert_eq!(c.label_index("inner#ext1#1\0"), Some(2));
        assert_eq!(c.label_index("inner"), None);
        assert_eq!(to_line_of(&c, 3), "GOTO : inner#ext1#1\0 :");
        assert_eq!(to_line_of(&c, 2), "LABEL : inner#ext1#1\0");
        assert_eq!(c.imported_commands_counter(), 3);
        // Parent's own label is untouched.
        assert_eq!(c.label_index("top"), Some(0));
    }

    #[test]
    fn document_mode_keeps_play_macro_single_row() {
        // `listCommands.Items`: the document stores one row per command;
        // PLAY MACRO is never expanded in place (only the playback
        // collection inlines).
        let mut c = MacroCommandsCollection::new();
        c.set_inline_play_macro(false);
        c.set_parser(parser(&[(
            "child.mcr",
            vec![label("inner"), goto("inner")],
        )]));
        c.add(label("top"));
        c.add(play("child.mcr"));
        c.add(stub());

        assert_eq!(c.len(), 3);
        assert_eq!(c.label_index("inner"), None);
        assert_eq!(c.label_index("inner#ext1#1\0"), None);
        assert_eq!(c.label_index("top"), Some(0));
        assert_eq!(c.imported_commands_counter(), 0);
        // Save/to_lines sees the PLAY MACRO row, not flattened children.
        assert!(c.to_lines().contains("PLAY MACRO"));
        assert!(!c.to_lines().contains("inner#ext1#1\0"));
    }

    #[test]
    fn playback_collection_inlines_from_document_commands() {
        // `PrepareCollectionForPlayback` + collection ctor: slicing the
        // document and building a playback collection expands PLAY MACRO
        // children fresh, with #ext suffixes and ImportedCommandsCounter.
        let mut doc = MacroCommandsCollection::new();
        doc.set_inline_play_macro(false);
        doc.set_parser(parser(&[(
            "child.mcr",
            vec![label("inner"), goto("inner")],
        )]));
        doc.add(label("top"));
        doc.add(play("child.mcr"));
        doc.add(stub());

        let slice: Vec<SharedCommand> = doc.commands().to_vec();
        let playback = doc.playback_collection(&slice);

        // 0 LABEL top, 1 PLAY MACRO, 2 LABEL inner#ext1, 3 GOTO inner#ext1,
        // 4 STUB (children inline immediately after their PLAY MACRO row).
        assert_eq!(playback.len(), 5);
        assert_eq!(playback.label_index("inner#ext1#1\0"), Some(2));
        assert_eq!(playback.imported_commands_counter(), 2);
        // The document is untouched — still 3 rows.
        assert_eq!(doc.len(), 3);
    }

    #[test]
    fn play_macro_missing_file_or_parser_inlines_nothing() {
        // No parser at all: PLAY MACRO is kept, nothing inlined (C#
        // File.Exists == false path).
        let mut c = MacroCommandsCollection::new();
        c.add(play("missing.mcr"));
        assert_eq!(c.len(), 1);
        assert_eq!(c.imported_commands_counter(), 0);

        // Parser present but file absent -> same.
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[]));
        c.add(play("missing.mcr"));
        assert_eq!(c.len(), 1);
        assert_eq!(c.imported_commands_counter(), 0);
    }

    #[test]
    fn nested_play_macro_gets_incrementing_ext_suffixes() {
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[
            ("parent.mcr", vec![play("child.mcr")]),
            ("child.mcr", vec![label("x"), goto("x")]),
        ]));
        c.add(play("parent.mcr"));

        // 0 PLAY parent, 1 PLAY child, 2 LABEL x#ext2, 3 GOTO x#ext2.
        assert_eq!(c.len(), 4);
        assert_eq!(to_line_of(&c, 2), "LABEL : x#ext2#2\0");
        assert_eq!(to_line_of(&c, 3), "GOTO : x#ext2#2\0 :");
        assert_eq!(c.label_index("x#ext2#2\0"), Some(2));
        // Imported: 2 child commands + the child PLAY MACRO line itself = 3.
        assert_eq!(c.imported_commands_counter(), 3);
    }

    #[test]
    fn cyclic_play_macro_inlining_terminates() {
        // a.mcr -> b.mcr -> a.mcr: the specified recurses until stack overflow;
        // this implementation keeps each PLAY MACRO command but skips re-inlining a
        // path already on the import stack.
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[
            ("a.mcr", vec![play("b.mcr"), label("in-a")]),
            ("b.mcr", vec![play("a.mcr"), label("in-b")]),
        ]));
        c.add(play("a.mcr"));

        // 0 PLAY a (kept); inlined a -> 1 PLAY b which inlines b ->
        // 2 PLAY a (kept, cycle -> no inline), 3 LABEL in-b#ext2;
        // then a's own 4 LABEL in-a#ext2 — the nested PLAY MACRO bumped
        // the shared counter mid-loop, so a's later sibling gets #ext2,
        // not the #ext1 its file's PLAY MACRO started with (C# quirk).
        assert_eq!(c.len(), 5);
        assert_eq!(to_line_of(&c, 3), "LABEL : in-b#ext2#2\0");
        assert_eq!(to_line_of(&c, 4), "LABEL : in-a#ext2#1\0");
        assert_eq!(c.label_index("in-b#ext2#2\0"), Some(3));
        assert_eq!(c.label_index("in-a#ext2#1\0"), Some(4));
    }

    #[test]
    fn self_referential_play_macro_terminates() {
        // A macro that plays ITSELF: the top-level commands are not on
        // the import stack, so the child inlines once; the child's own
        // PLAY MACRO row is kept but not re-inlined (cycle guard)
        // instead of recursing until stack overflow.
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[("a.mcr", vec![play("a.mcr"), label("in-a")])]));
        c.add(play("a.mcr"));
        c.add(stub());

        // 0 PLAY a, 1 PLAY a (kept, cycle), 2 LABEL in-a#ext1, 3 STUB.
        assert_eq!(c.len(), 4);
        assert_eq!(to_line_of(&c, 2), "LABEL : in-a#ext1#1\0");
        assert_eq!(c.label_index("in-a#ext1#1\0"), Some(2));
        assert_eq!(c.imported_commands_counter(), 2);
    }

    #[test]
    fn play_macro_truncation_warns_once_and_missing_child_stays_silent() {
        // Cycle truncation is reported through the message handler
        // exactly once per build, however many rows are truncated —
        // playback continues, but not silently.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = MacroCommandsCollection::new();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.set_parser(parser(&[("a.mcr", vec![play("a.mcr"), play("a.mcr")])]));
        c.add(play("a.mcr"));
        c.add(play("a.mcr"));
        {
            let w = warnings.lock().unwrap();
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].contains("PLAY MACRO \"a.mcr\""), "{}", w[0]);
            assert!(w[0].contains("cycle"), "{}", w[0]);
        }

        // A missing child keeps the specified silent leniency, and a
        // shared (diamond) child is not a truncation: no warning.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = MacroCommandsCollection::new();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.set_parser(parser(&[("child.mcr", vec![label("inner")])]));
        c.add(play("missing.mcr"));
        c.add(play("child.mcr"));
        c.add(play("child.mcr"));
        assert!(warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn play_macro_nul_path_warns_once_and_inlines_nothing() {
        // Regression: a stored PLAY MACRO path carrying an
        // embedded NUL (hand-edited file) can name no file on any
        // filesystem, but playback inlined nothing silently —
        // indistinguishable from a missing optional child, so the
        // user believed the child had run. It now warns once
        // (the echoed path spells the NUL out instead of
        // truncating the warning) and still inlines nothing; a
        // merely missing child stays silent, as pinned above.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = MacroCommandsCollection::new();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.set_parser(parser(&[("child.mcr", vec![label("inner")])]));
        c.add(play("child\0evil.mcr"));
        c.add(play("\0child.mcr"));
        c.add(play("missing.mcr"));
        assert_eq!(c.len(), 3, "rows kept, nothing inlined");
        let w = warnings.lock().unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains(r#"PLAY MACRO "child\0evil.mcr""#), "{}", w[0]);
        assert!(w[0].contains("NUL"), "{}", w[0]);
        assert!(!w[0].contains('\0'), "{}", w[0]);
    }

    #[test]
    fn play_macro_nul_and_truncation_warnings_have_separate_latches() {
        // Regression: the stored-NUL refusal shared the truncation
        // warning's once-latch, so a cycle/depth/budget truncation
        // earlier in the same build swallowed the NUL warning and
        // the NUL child inlined nothing with no explanation at all.
        // The two warnings are about different rows and different
        // fixes, so each must fire once independently, in either
        // order, however often each condition repeats.
        for nul_first in [false, true] {
            let warnings = Arc::new(Mutex::new(Vec::new()));
            let w = warnings.clone();
            let mut c = MacroCommandsCollection::new();
            c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
            c.set_parser(parser(&[("a.mcr", vec![play("a.mcr"), play("a.mcr")])]));
            let add_nul = |c: &mut MacroCommandsCollection| {
                c.add(play("child\0evil.mcr"));
                c.add(play("\0child.mcr"));
            };
            let add_cycle = |c: &mut MacroCommandsCollection| {
                c.add(play("a.mcr"));
                c.add(play("a.mcr"));
            };
            if nul_first {
                add_nul(&mut c);
                add_cycle(&mut c);
            } else {
                add_cycle(&mut c);
                add_nul(&mut c);
            }
            let w = warnings.lock().unwrap();
            assert_eq!(w.len(), 2, "nul_first={nul_first}: {w:?}");
            assert_eq!(
                w.iter().filter(|m| m.contains("cycle")).count(),
                1,
                "nul_first={nul_first}: {w:?}"
            );
            assert_eq!(
                w.iter().filter(|m| m.contains("NUL")).count(),
                1,
                "nul_first={nul_first}: {w:?}"
            );
        }
    }

    #[test]
    fn play_macro_depth_cap_warns_once() {
        let mut files: Vec<(String, Vec<SharedCommand>)> = Vec::new();
        for i in 0..150 {
            files.push((format!("l{i}.mcr"), vec![play(&format!("l{}.mcr", i + 1))]));
        }
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = MacroCommandsCollection::new();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.set_parser(parser(
            &files
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect::<Vec<_>>(),
        ));
        c.add(play("l0.mcr"));
        let w = warnings.lock().unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("depth limit"), "{}", w[0]);
    }

    #[test]
    fn diamond_play_macro_inlines_shared_child_twice() {
        // A -> B -> D and A -> C -> D is NOT a cycle: D is off the
        // import stack by the time C inlines it, so both copies play,
        // each with its own `#ext<N>` label namespace. The parser
        // builds fresh commands per call like the production file
        // parser (a shared Arc would accumulate both suffixes).
        struct DiamondParser;
        impl MacroFileParser for DiamondParser {
            fn parse_file(&self, path: &Path) -> Vec<SharedCommand> {
                match path.to_str().unwrap_or_default() {
                    "b.mcr" => vec![play("d.mcr"), label("b")],
                    "c.mcr" => vec![play("d.mcr"), label("c")],
                    "d.mcr" => vec![label("d")],
                    _ => Vec::new(),
                }
            }
        }
        let mut c = MacroCommandsCollection::new();
        c.set_parser(DiamondParser);
        c.add(play("b.mcr"));
        c.add(play("c.mcr"));

        // 0 PLAY b, 1 PLAY d, 2 LABEL d#ext2, 3 LABEL b#ext2,
        // 4 PLAY c, 5 PLAY d, 6 LABEL d#ext4, 7 LABEL c#ext4 — the
        // nested PLAY MACRO bumps the shared counter mid-file, so the
        // sibling LABEL after it shares the child's suffix (C# quirk).
        assert_eq!(c.len(), 8);
        assert_eq!(c.label_index("d#ext2#2\0"), Some(2));
        assert_eq!(c.label_index("b#ext2#1\0"), Some(3));
        assert_eq!(c.label_index("d#ext4#4\0"), Some(6));
        assert_eq!(c.label_index("c#ext4#3\0"), Some(7));
        assert_eq!(c.imported_commands_counter(), 6);
    }

    #[test]
    fn deep_play_macro_chain_stops_at_depth_cap() {
        // A 150-deep include chain (no cycle, no branching): the
        // depth cap stops inlining at PLAY_MACRO_MAX_DEPTH instead of
        // recursing unboundedly; PLAY MACRO rows past the cap are
        // kept, their files are not inlined.
        let mut files: Vec<(String, Vec<SharedCommand>)> = Vec::new();
        for i in 0..150 {
            files.push((
                format!("l{i}.mcr"),
                vec![play(&format!("l{}.mcr", i + 1)), label(&format!("l{i}"))],
            ));
        }
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(
            &files
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect::<Vec<_>>(),
        ));
        c.add(play("l0.mcr"));

        // PLAY l0..l100 (101 rows; l100 sits at the depth cap and is
        // not expanded), then LABEL l99..l0 in reverse (100 rows).
        // Every LABEL is suffixed after its nested PLAY MACRO subtree
        // bumped the counter to the cap, so all carry #ext100.
        assert_eq!(c.len(), 201);
        assert_eq!(c.imported_commands_counter(), 200);
        assert_eq!(to_line_of(&c, 100), "PLAY MACRO : l100.mcr");
        assert_eq!(c.label_index("l99#ext100#100\0"), Some(101));
        assert_eq!(c.label_index("l0#ext100#1\0"), Some(200));
    }

    #[test]
    fn empty_and_corrupt_child_files_inline_nothing() {
        // Through the production parser wiring (`playback_collection`):
        // an empty child and a child with one malformed line both
        // inline nothing — the strict parse drops the WHOLE corrupt
        // child, including its valid first line — but each PLAY MACRO
        // still bumps the `#ext` counter, so the next good child's
        // labels start at #ext3.
        let dir = std::env::temp_dir().join(format!("or-coll-playmacro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("empty.mcr"), "").unwrap();
        std::fs::write(dir.join("corrupt.mcr"), "LABEL : lost\nDELAY : notanint\n").unwrap();
        std::fs::write(dir.join("good.mcr"), "LABEL : inner\n").unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();

        let c = playback_collection(vec![
            play(&path("empty.mcr")),
            play(&path("corrupt.mcr")),
            play(&path("good.mcr")),
        ]);

        // 0/1/2 PLAY MACRO rows kept, 3 LABEL inner#ext3 — the corrupt
        // child's LABEL never appears in any suffix namespace.
        assert_eq!(c.len(), 4);
        assert_eq!(c.label_index("inner#ext3#3\0"), Some(3));
        assert_eq!(c.label_index("lost#ext2#2\0"), None);
        assert_eq!(c.imported_commands_counter(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cycle guard keys on the canonicalised path, so a macro that
    /// reaches itself through a symlink or a `./` spelling is still a
    /// cycle: the inner PLAY MACRO row is kept, not re-inlined.
    #[cfg(unix)]
    #[test]
    fn play_macro_cycle_through_symlink_or_dot_spelling_terminates() {
        let dir =
            std::env::temp_dir().join(format!("or-coll-playmacro-cycle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        let link = dir.join("link.mcr");
        std::fs::write(
            &a,
            format!("PLAY MACRO : {}\nLABEL : in-a\n", link.display()),
        )
        .unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(
            &b,
            format!("PLAY MACRO : {}/./b.mcr\nLABEL : in-b\n", dir.display()),
        )
        .unwrap();

        for (path, label) in [(&a, "in-a#ext1#1\0"), (&b, "in-b#ext1#1\0")] {
            let c = playback_collection(vec![play(&path.to_string_lossy())]);
            // PLAY row, the kept inner PLAY row, then the label: the
            // self-reference was not expanded a second time.
            assert_eq!(c.len(), 3, "{}", path.display());
            assert_eq!(c.label_index(label), Some(2));
            assert_eq!(c.imported_commands_counter(), 2);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A PLAY MACRO naming a directory or an empty filename inlines
    /// nothing (the read fails, like a missing file) and does not
    /// disturb the rows around it; each still bumps the `#ext`
    /// counter, so the next good child's labels start at #ext3.
    #[test]
    fn play_macro_directory_or_empty_path_inlines_nothing() {
        let dir =
            std::env::temp_dir().join(format!("or-coll-playmacro-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("good.mcr"), "LABEL : inner\n").unwrap();

        let c = playback_collection(vec![
            play(&dir.to_string_lossy()),
            play(""),
            play(&dir.join("good.mcr").to_string_lossy()),
        ]);

        assert_eq!(c.len(), 4);
        assert_eq!(c.label_index("inner#ext3#3\0"), Some(3));
        assert_eq!(c.imported_commands_counter(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_play_macro_splits_label_goto_suffixes() {
        // C# evaluates `"#ext" + _nestedPlayMacroCounter` per item inside
        // the import loop: a nested PLAY MACRO between a LABEL and its
        // GOTO bumps the counter, so the pair ends up with DIFFERENT
        // suffixes and the jump is broken — an specified quirk kept 1:1.
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[
            ("parent.mcr", vec![label("x"), play("child.mcr"), goto("x")]),
            ("child.mcr", vec![stub()]),
        ]));
        c.add(play("parent.mcr"));

        // 0 PLAY parent, 1 LABEL x#ext1, 2 PLAY child, 3 STUB (child's),
        // 4 GOTO x#ext2 — the goto no longer targets the label.
        assert_eq!(to_line_of(&c, 1), "LABEL : x#ext1#1\0");
        assert_eq!(to_line_of(&c, 4), "GOTO : x#ext2#1\0 :");
        assert_eq!(c.label_index("x#ext1#1\0"), Some(1));
        assert!(c.label_index("x#ext2#1\0").is_none());
    }

    #[test]
    fn play_macro_total_command_budget_bounds_expansion() {
        // Binary include tree: each level.mcr plays the next level twice,
        // so inlining would produce 2^depth commands — far past the depth
        // cap's reach. The total-command budget must stop expansion
        // (PLAY MACRO rows kept, files not inlined) instead of OOMing.
        const DEPTH: usize = 20; // 2^20 = 1_048_576 >> PLAY_MACRO_MAX_COMMANDS
        let mut files: Vec<(String, Vec<SharedCommand>)> = Vec::new();
        for i in (0..DEPTH).rev() {
            let next = format!("l{}.mcr", i + 1);
            let cmds = if i + 1 == DEPTH {
                vec![stub()]
            } else {
                vec![play(&next), play(&next)]
            };
            files.push((format!("l{}.mcr", i), cmds));
        }
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(
            &files
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect::<Vec<_>>(),
        ));
        c.add(play("l0.mcr"));

        // Bounded: the mid-file break makes the cap exact — expansion
        // stops the moment `commands.len()` reaches PLAY_MACRO_MAX_COMMANDS.
        let cap = MacroCommandsCollection::PLAY_MACRO_MAX_COMMANDS;
        assert!(
            c.len() >= cap,
            "expansion should reach the budget, got {}",
            c.len()
        );
        assert!(
            c.len() <= cap + MacroCommandsCollection::PLAY_MACRO_MAX_DEPTH * 4,
            "collection blew past the budget: {} commands",
            c.len()
        );
        // PLAY MACRO rows past the budget are kept, not expanded.
        assert!(c.imported_commands_counter() > 0);
    }

    #[test]
    fn two_play_macros_use_ext1_then_ext2() {
        let mut c = MacroCommandsCollection::new();
        let child = || vec![label("same")];
        c.set_parser(parser(&[("a.mcr", child()), ("b.mcr", child())]));
        c.add(play("a.mcr"));
        c.add(play("b.mcr"));
        assert_eq!(c.label_index("same#ext1#1\0"), Some(1));
        assert_eq!(c.label_index("same#ext2#2\0"), Some(3));
        assert_eq!(c.imported_commands_counter(), 2);
    }

    /// The index a GOTO row at `i` jumps to, resolved through the
    /// collection's label map exactly as playback resolves it.
    fn goto_target(c: &MacroCommandsCollection, i: usize) -> Option<usize> {
        let line = to_line_of(c, i);
        let name = line.strip_prefix("GOTO : ").expect("GOTO row");
        // The writer shields a trailing-NUL label name behind a
        // sacrificial " :" the loader strips; resolve the name the
        // loader would recover, as playback's field does.
        let name = name.strip_suffix(" :").unwrap_or(name);
        c.label_index(name)
    }

    #[test]
    fn parent_goto_spelled_like_suffixed_child_label_does_not_enter_child() {
        // Label names are free text: a parent GOTO can literally spell
        // the child's suffixed label name (`inner#ext1`). Scoped
        // semantics say it names a parent label — there is none, so it
        // must stay a missing-label no-op, not jump into the child.
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[(
            "child.mcr",
            vec![label("inner"), goto("inner")],
        )]));
        c.add(goto("inner#ext1")); // 0
        c.add(play("child.mcr")); // 1, inlines 2 LABEL, 3 GOTO
        assert_eq!(c.label_index("inner#ext1"), None);
        assert_eq!(goto_target(&c, 0), None);
        // The child's own pair still resolves inside the child.
        assert_eq!(goto_target(&c, 3), Some(2));
    }

    #[test]
    fn parent_label_spelled_like_suffixed_child_label_stays_parent_scoped() {
        // A parent LABEL literally named `inner#ext1` is the parent's
        // own label: the child's `inner` must not shadow it (label
        // after the PLAY MACRO) nor be shadowed by it (label before),
        // and neither side may raise the duplicate-LABEL warning.
        for label_first in [false, true] {
            let warnings = Arc::new(Mutex::new(Vec::new()));
            let w = warnings.clone();
            let mut c = MacroCommandsCollection::new();
            c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
            c.set_parser(parser(&[(
                "child.mcr",
                vec![label("inner"), goto("inner")],
            )]));
            let (parent_label, child_label, child_goto, parent_goto) = if label_first {
                c.add(label("inner#ext1")); // 0
                c.add(play("child.mcr")); // 1, inlines 2 LABEL, 3 GOTO
                c.add(goto("inner#ext1")); // 4
                (0, 2, 3, 4)
            } else {
                c.add(play("child.mcr")); // 0, inlines 1 LABEL, 2 GOTO
                c.add(label("inner#ext1")); // 3
                c.add(goto("inner#ext1")); // 4
                (3, 1, 2, 4)
            };
            assert_eq!(
                c.label_index("inner#ext1"),
                Some(parent_label),
                "label_first={label_first}"
            );
            assert_eq!(goto_target(&c, parent_goto), Some(parent_label));
            assert_eq!(goto_target(&c, child_goto), Some(child_label));
            assert!(
                warnings.lock().unwrap().is_empty(),
                "label_first={label_first}: {:?}",
                warnings.lock().unwrap()
            );
        }
    }

    #[test]
    fn nested_child_label_does_not_shadow_same_named_outer_child_label() {
        // The per-item counter evaluation gives the outer child's
        // rows after its nested PLAY MACRO the same counter value as
        // the grandchild's rows. Same authored name on both sides
        // must still scope per macro: each GOTO lands on its own
        // file's LABEL, with no duplicate warning.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = MacroCommandsCollection::new();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.set_parser(parser(&[
            ("child.mcr", vec![play("grand.mcr"), label("x"), goto("x")]),
            ("grand.mcr", vec![label("x"), goto("x")]),
        ]));
        c.add(play("child.mcr"));
        // 0 PLAY child, 1 PLAY grand, 2 LABEL x (grand), 3 GOTO x
        // (grand), 4 LABEL x (child), 5 GOTO x (child).
        assert_eq!(goto_target(&c, 3), Some(2));
        assert_eq!(goto_target(&c, 5), Some(4));
        assert!(
            warnings.lock().unwrap().is_empty(),
            "{:?}",
            warnings.lock().unwrap()
        );
    }

    #[test]
    fn sibling_children_with_suffix_like_authored_names_stay_scoped() {
        // One sibling authors `x`, the next authors the suffix-like
        // `x#ext1`: each GOTO resolves to its own file's LABEL.
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[
            ("a.mcr", vec![label("x"), goto("x")]),
            ("b.mcr", vec![label("x#ext1"), goto("x#ext1")]),
        ]));
        c.add(play("a.mcr")); // 0, inlines 1 LABEL, 2 GOTO
        c.add(play("b.mcr")); // 3, inlines 4 LABEL, 5 GOTO
        assert_eq!(goto_target(&c, 2), Some(1));
        assert_eq!(goto_target(&c, 5), Some(4));
        // No authored spelling resolves to an imported label.
        assert_eq!(c.label_index("x"), None);
        assert_eq!(c.label_index("x#ext1"), None);
        assert_eq!(c.label_index("x#ext1#ext2"), None);
    }

    #[test]
    fn same_child_played_twice_scopes_each_expansion() {
        // The same file inlined twice: each expansion's GOTO lands
        // on that expansion's LABEL. The parser builds fresh
        // commands per call like the production file parser.
        struct FreshParser;
        impl MacroFileParser for FreshParser {
            fn parse_file(&self, path: &Path) -> Vec<SharedCommand> {
                match path.to_str().unwrap_or_default() {
                    "child.mcr" => vec![label("x"), goto("x")],
                    _ => Vec::new(),
                }
            }
        }
        let mut c = MacroCommandsCollection::new();
        c.set_parser(FreshParser);
        c.add(play("child.mcr")); // 0, inlines 1 LABEL, 2 GOTO
        c.add(play("child.mcr")); // 3, inlines 4 LABEL, 5 GOTO
        assert_eq!(goto_target(&c, 2), Some(1));
        assert_eq!(goto_target(&c, 5), Some(4));
    }

    #[test]
    fn last_cmd_played_subtracts_imported_counter() {
        let mut c = MacroCommandsCollection::new();
        c.set_parser(parser(&[("child.mcr", vec![stub(), stub(), stub()])]));
        c.add(stub());
        c.add(play("child.mcr")); // inlines 3 -> list: STUB, PLAY, x3
        assert_eq!(c.imported_commands_counter(), 3);
        assert_eq!(c.len(), 5);
        // Only imported rows BEFORE the position subtract: past the
        // end clamps to the 2 document rows; at the first child row
        // (curr 2) both document rows have played; inside the child
        // (curr 3) the PLAY MACRO row is still the last document
        // row. Subtracting the total counter reported -1 at curr 2.
        assert_eq!(c.last_cmd_played(6), 2);
        assert_eq!(c.last_cmd_played(2), 2);
        assert_eq!(c.last_cmd_played(3), 2);
    }

    #[test]
    fn insert_at_shifts_label_indices_without_registering() {
        let mut c = MacroCommandsCollection::new();
        c.add(stub()); // 0
        c.add(label("a")); // 1
        c.add(stub()); // 2
        c.insert_at(1, label("new")); // inserted label NOT registered (C# quirk)
        assert_eq!(c.len(), 4);
        assert_eq!(c.label_index("a"), Some(2));
        assert_eq!(c.label_index("new"), None);
    }

    #[test]
    fn remove_range_and_remove_at_keep_labels_in_sync() {
        let mut c = MacroCommandsCollection::new();
        c.add(label("a")); // 0
        c.add(stub()); // 1
        c.add(label("b")); // 2
        c.add(stub()); // 3
        c.remove_at(1);
        assert_eq!(c.label_index("a"), Some(0));
        assert_eq!(c.label_index("b"), Some(1));
        c.remove_range(0, 2); // removes a@0 and b@1
        assert_eq!(c.len(), 1);
        assert!(c.label_commands().is_empty());
        assert_eq!(c.label_index("b"), None);
    }

    #[test]
    fn removing_first_duplicate_label_promotes_the_shadow() {
        // The second LABEL "dup" lost the first-wins race in `add` and
        // was never registered; removing the registered first one must
        // not leave GOTO with no target while a LABEL row remains.
        for remove in ["at", "range", "indices"] {
            let mut c = MacroCommandsCollection::new();
            c.add(label("dup")); // 0, registered
            c.add(stub()); // 1
            c.add(label("dup")); // 2, shadow
            c.add(stub()); // 3
            assert_eq!(c.label_index("dup"), Some(0), "{remove}");
            match remove {
                "at" => c.remove_at(0),
                "range" => c.remove_range(0, 1),
                _ => c.remove_indices(&[0]),
            }
            assert_eq!(c.label_index("dup"), Some(1), "{remove}");
            // Removing the promoted shadow too drops the name for good.
            c.remove_at(1);
            assert_eq!(c.label_index("dup"), None, "{remove}");
        }
        // An inserted LABEL under a different name stays unregistered
        // even when an unrelated registered label is removed.
        let mut c = MacroCommandsCollection::new();
        c.add(label("a"));
        c.insert_at(1, label("inserted"));
        c.remove_at(0);
        assert_eq!(c.label_index("a"), None);
        assert_eq!(c.label_index("inserted"), None);
    }

    #[test]
    fn out_of_range_indices_do_not_panic() {
        let mut c = MacroCommandsCollection::new();
        c.remove_at(0); // empty: no-op
        c.add(label("a"));
        c.add(stub());
        // Stale insert index past the end appends (insert_range_at parity).
        c.insert_at(99, stub());
        assert_eq!(c.len(), 3);
        assert_eq!(c.label_index("a"), Some(0));
        // Stale remove index is a no-op, labels untouched.
        c.remove_at(99);
        c.remove_at(usize::MAX);
        assert_eq!(c.len(), 3);
        assert_eq!(c.label_index("a"), Some(0));
        // Play slices at the extreme index clamp instead of overflowing.
        assert_eq!(c.take(usize::MAX).len(), 3);
        assert_eq!(c.skip(usize::MAX).len(), 0);
        assert_eq!(c.at_cursor(usize::MAX).len(), 0);
        assert_eq!(c.select(&[usize::MAX]).len(), 0);
        // Extreme insert indices clamp to the end like 99 does.
        c.insert_at(usize::MAX, comment("tail"));
        c.insert_range_at(usize::MAX, [comment("tail2")]);
        assert_eq!(c.len(), 5);
        assert_eq!(to_line_of(&c, 3), "COMMENT : tail");
        assert_eq!(to_line_of(&c, 4), "COMMENT : tail2");
        assert_eq!(c.label_index("a"), Some(0));
        // A huge index clamps to the end instead of wrapping: all
        // 5 rows are document rows here.
        assert_eq!(c.last_cmd_played(usize::MAX), 5);
    }

    /// Boundary shapes the stale-index test does not cover: inserts
    /// exactly at `len`, repeated inserts at one position, and
    /// empty / reversed / over-long removal ranges.
    #[test]
    fn boundary_inserts_and_removal_ranges_keep_order() {
        let mut c = MacroCommandsCollection::new();
        c.set_inline_play_macro(false);
        // Empty collection: every removal shape is a no-op.
        c.remove_range(0, 0);
        c.remove_range(5, 2); // reversed
        c.remove_range(usize::MAX, usize::MAX);
        c.remove_indices(&[0, usize::MAX]);
        assert!(c.is_empty());

        c.add(comment("a"));
        c.add(label("mid"));
        // Insert exactly at len appends; a run past the end keeps
        // its internal order.
        c.insert_at(2, comment("b"));
        c.insert_range_at(99, [comment("c"), comment("d")]);
        assert_eq!(
            c.to_lines(),
            "COMMENT : a\nLABEL : mid\nCOMMENT : b\nCOMMENT : c\nCOMMENT : d\n"
        );
        assert_eq!(c.label_index("mid"), Some(1));
        // Repeated single inserts at one position stack in reverse
        // (each new row lands before the previous one) — callers
        // that need run order use insert_range_at.
        c.insert_at(1, comment("x"));
        c.insert_at(1, comment("y"));
        assert_eq!(to_line_of(&c, 1), "COMMENT : y");
        assert_eq!(to_line_of(&c, 2), "COMMENT : x");
        assert_eq!(c.label_index("mid"), Some(3));
        // Empty and reversed ranges remove nothing; an over-long
        // end clamps to len.
        c.remove_range(2, 2);
        c.remove_range(4, 1);
        assert_eq!(c.len(), 7);
        c.remove_range(5, usize::MAX);
        assert_eq!(c.len(), 5);
        assert_eq!(c.label_index("mid"), Some(3));
        // A range starting at len removes nothing even with a
        // huge end.
        c.remove_range(5, usize::MAX);
        assert_eq!(c.len(), 5);
        // Slice boundaries: take(0) is the first row only,
        // skip(len) / at_cursor(len) are empty.
        assert_eq!(c.take(0).len(), 1);
        assert_eq!(c.skip(0).len(), 5);
        assert_eq!(c.skip(5).len(), 0);
        assert_eq!(c.at_cursor(5).len(), 0);
    }

    /// Property-style invariant over a deterministic mixed sequence
    /// (add / insert / insert-range / remove-at / remove-range /
    /// remove-indices / clear, with boundary and stale indices):
    /// the row order always matches a plain Vec model, and every
    /// LABEL name resolves to its FIRST row still present (added
    /// labels only — inserted labels stay unregistered by design),
    /// including after the registered row is removed and a shadow
    /// duplicate is promoted.
    #[test]
    fn mixed_operations_match_model_and_label_invariant() {
        // Small deterministic PRNG (xorshift64) — no extra deps.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let label_names = ["a", "b", "c"];
        let mut c = MacroCommandsCollection::new();
        c.set_inline_play_macro(false);
        let mut model: Vec<String> = Vec::new();
        let mut serial = 0usize;
        // Index generator biased to the boundaries: 0, len-1, len,
        // len+2 and usize::MAX all occur.
        let pick_index = |next: &mut dyn FnMut() -> u64, len: usize| match next() % 6 {
            0 => 0,
            1 => len.saturating_sub(1),
            2 => len,
            3 => len + 2,
            4 => usize::MAX,
            _ => (next() as usize) % (len + 1),
        };
        for step in 0..600 {
            let len = model.len();
            // Keep the model small so removals/clears stay frequent.
            let op = if len > 40 { 4 + next() % 4 } else { next() % 8 };
            match op {
                0 => {
                    let name = label_names[(next() % 3) as usize];
                    c.add(label(name));
                    model.push(format!("LABEL : {name}"));
                }
                1 => {
                    serial += 1;
                    let text = format!("n{serial}");
                    c.add(comment(&text));
                    model.push(format!("COMMENT : {text}"));
                }
                2 => {
                    serial += 1;
                    let text = format!("n{serial}");
                    let at = pick_index(&mut next, len);
                    c.insert_at(at, comment(&text));
                    model.insert(at.min(len), format!("COMMENT : {text}"));
                }
                3 => {
                    let at = pick_index(&mut next, len);
                    let mut run = Vec::new();
                    let mut lines = Vec::new();
                    for _ in 0..next() % 4 {
                        serial += 1;
                        let text = format!("n{serial}");
                        run.push(comment(&text));
                        lines.push(format!("COMMENT : {text}"));
                    }
                    c.insert_range_at(at, run);
                    let at = at.min(len);
                    for (i, line) in lines.into_iter().enumerate() {
                        model.insert(at + i, line);
                    }
                }
                4 => {
                    let at = pick_index(&mut next, len);
                    c.remove_at(at);
                    if at < len {
                        model.remove(at);
                    }
                }
                5 => {
                    let start = pick_index(&mut next, len);
                    let end = pick_index(&mut next, len);
                    c.remove_range(start, end);
                    let end = end.min(len);
                    if start < end {
                        model.drain(start..end);
                    }
                }
                6 => {
                    let indices: Vec<usize> = (0..next() % 5)
                        .map(|_| pick_index(&mut next, len))
                        .collect();
                    c.remove_indices(&indices);
                    let mut pos = 0usize;
                    model.retain(|_| {
                        let keep = !indices.contains(&pos);
                        pos += 1;
                        keep
                    });
                }
                _ => {
                    c.clear();
                    model.clear();
                }
            }
            assert_eq!(c.len(), model.len(), "step {step} op {op}");
            let expected: String = model.iter().map(|l| format!("{l}\n")).collect();
            assert_eq!(c.to_lines(), expected, "step {step} op {op}");
            for name in label_names {
                let first = model.iter().position(|l| l == &format!("LABEL : {name}"));
                assert_eq!(
                    c.label_index(name),
                    first,
                    "step {step} op {op} label {name}"
                );
            }
            assert_eq!(
                c.label_commands().len(),
                label_names
                    .iter()
                    .filter(|name| model.iter().any(|l| l == &format!("LABEL : {name}")))
                    .count(),
                "step {step} op {op}"
            );
        }
    }

    #[test]
    fn play_special_slices_match_csharp_semantics() {
        let mut c = MacroCommandsCollection::new();
        for i in 0..5 {
            c.add(Arc::new(Mutex::new(Stub)));
            let _ = i;
        }
        // PlaySelection: selected indices in order.
        assert_eq!(c.select(&[4, 1, 1]).len(), 3);
        assert_eq!(c.select(&[9]).len(), 0);
        // PlayFromCursor: Skip(start).
        assert_eq!(c.skip(3).len(), 2);
        // PlayToCursor: Take(cursor + 1) -> take() takes inclusive end.
        assert_eq!(c.take(2).len(), 3);
        assert_eq!(c.take(99).len(), 5);
        // PlayAtCursorStep.
        assert_eq!(c.at_cursor(2).len(), 1);
        assert_eq!(c.at_cursor(9).len(), 0);
    }

    #[test]
    fn to_lines_serializes_each_command() {
        let mut c = MacroCommandsCollection::new();
        c.add(label("start"));
        c.add(goto("start"));
        c.add(Arc::new(Mutex::new(CommentCommand {
            text: "t".to_string(),
        })));
        assert_eq!(c.to_lines(), "LABEL : start\nGOTO : start\nCOMMENT : t\n");
    }

    #[test]
    fn clear_resets_everything() {
        let mut c = MacroCommandsCollection::new();
        c.add(label("a"));
        c.clear();
        assert!(c.is_empty());
        assert!(c.label_commands().is_empty());
        assert_eq!(c.imported_commands_counter(), 0);
    }

    #[test]
    fn file_macro_parser_reads_file_and_missing_is_empty() {
        // Fixture committed under tests/fixtures/mcr/ for the future mcr
        // parser; here the injected parse fn just counts lines.
        let p = FileMacroParser::new(|text: &str| {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|_| stub())
                .collect::<Vec<SharedCommand>>()
        });
        let cmds = p.parse_file(Path::new("tests/fixtures/mcr/playmacro_child.mcr"));
        assert_eq!(cmds.len(), 3);
        assert!(p
            .parse_file(Path::new("tests/fixtures/mcr/does_not_exist.mcr"))
            .is_empty());
    }

    /// `PLAY MACRO : sub\child.mcr` authored on Windows must inline on
    /// Unix too; verbatim, the backslash spelling names a nonexistent
    /// literal file and the child macro silently never plays.
    #[cfg(unix)]
    #[test]
    fn play_macro_resolves_windows_separator_path_on_unix() {
        let dir = std::env::temp_dir().join(format!("or-coll-winsep-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("child.mcr"), "COMMENT : a\nCOMMENT : b\n").unwrap();

        let mut c = MacroCommandsCollection::new();
        c.set_parser(FileMacroParser::new(|text: &str| {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|_| stub())
                .collect::<Vec<SharedCommand>>()
        }));
        c.add(play(&format!("{}\\sub\\child.mcr", dir.display())));
        assert_eq!(c.len(), 3, "PLAY MACRO row + 2 inlined children");
        assert_eq!(c.imported_commands_counter(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------- poisoned-mutex recovery ----------
//
// `add_inner` reads `label_name()`/`play_macro_path()` and `to_lines`
// reads `to_line()` — all through `lock().unwrap_or_else(|e| e.into_inner())`.
// A command whose mutex was poisoned by an earlier panicking holder must
// still index its LABEL and still serialize, not silently vanish.

#[cfg(test)]
mod poison_tests {
    use super::*;
    use crate::commands::flow::{CommentCommand, LabelCommand};
    use std::sync::Mutex;

    fn label(name: &str) -> SharedCommand {
        Arc::new(Mutex::new(LabelCommand {
            label_name: name.to_string(),
        }))
    }

    fn comment(text: &str) -> SharedCommand {
        Arc::new(Mutex::new(CommentCommand {
            text: text.to_string(),
        }))
    }

    /// Poison `shared`'s mutex: panic while holding the guard so the next
    /// `lock()` returns `Err(PoisonError)`.
    fn poison(shared: &SharedCommand) {
        let inner = shared.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = inner.lock().unwrap();
            panic!("intentional mutex poison");
        }));
        assert!(shared.lock().is_err());
    }

    /// `add_inner`'s read path (`label_name()` for the label index) recovers
    /// a poisoned mutex — the LABEL is still registered — and `to_lines`
    /// still emits the command's line.
    #[test]
    fn add_and_to_lines_recover_poisoned_command() {
        let poisoned = label("kept");
        poison(&poisoned);
        let mut c = MacroCommandsCollection::new();
        c.add(poisoned);
        c.add(comment("after"));
        assert_eq!(c.len(), 2);
        // The poisoned label still landed in the index (read-path recovery).
        assert_eq!(c.label_index("kept"), Some(0));
        assert_eq!(c.to_lines(), "LABEL : kept\nCOMMENT : after\n");
    }

    /// Bulk insert/remove must match the per-row `insert_at`/`remove_at`
    /// semantics exactly (label indices shifted once, inserted LABELs
    /// unregistered, removed LABELs dropped) while staying linear —
    /// the per-row loops measured ~15 s for 50k rows into a 100k macro.
    #[test]
    fn bulk_insert_and_remove_indices_match_per_row_semantics() {
        let mut c = MacroCommandsCollection::new();
        c.set_inline_play_macro(false);
        c.add(label("a"));
        c.add(comment("x"));
        c.add(label("b"));
        c.add(comment("y"));
        // Inserted label "c" is NOT registered (insert_at parity);
        // existing labels at/past the point shift by the run length.
        c.insert_range_at(1, [comment("p"), label("c"), comment("q")]);
        assert_eq!(c.len(), 7);
        assert_eq!(c.label_index("a"), Some(0));
        assert_eq!(c.label_index("b"), Some(5));
        assert_eq!(c.label_index("c"), None);
        // Non-contiguous removal incl. a label row, duplicates and an
        // out-of-range index: survivors keep order, labels remap.
        c.remove_indices(&[5, 1, 1, 99, 3]);
        assert_eq!(c.len(), 4);
        assert_eq!(c.label_index("a"), Some(0));
        assert_eq!(c.label_index("b"), None);
        assert_eq!(
            c.to_lines(),
            "LABEL : a\nLABEL : c\nCOMMENT : x\nCOMMENT : y\n"
        );
        // Empty / no-op bulk ops change nothing.
        c.insert_range_at(2, []);
        c.remove_indices(&[]);
        assert_eq!(c.len(), 4);
    }

    /// Scaling guard (loose bound, not a benchmark): bulk-inserting and
    /// bulk-deleting 50k rows in a 50k macro with 5k labels is a few
    /// linear passes (milliseconds); the old per-row loops needed
    /// multiple seconds in a debug build, so 2 s separates them with
    /// wide margin on a loaded machine.
    #[test]
    fn bulk_ops_on_large_macro_are_not_quadratic() {
        let mut c = MacroCommandsCollection::new();
        c.set_inline_play_macro(false);
        for i in 0..50_000 {
            if i % 10 == 0 {
                c.add(label(&format!("l{i}")));
            } else {
                c.add(comment("x"));
            }
        }
        let run: Vec<SharedCommand> = (0..50_000).map(|_| comment("p")).collect();
        let t = std::time::Instant::now();
        c.insert_range_at(25_000, run);
        assert_eq!(c.len(), 100_000);
        assert_eq!(c.label_index("l49990"), Some(99_990));
        let all: Vec<usize> = (0..100_000).collect();
        c.remove_indices(&all);
        assert_eq!(c.len(), 0);
        assert!(
            t.elapsed() < std::time::Duration::from_secs(2),
            "bulk insert+remove took {:?}",
            t.elapsed()
        );
    }

    /// A poisoned non-label command has no label/play_macro reads to do in
    /// `add_inner`, but `to_lines` must still emit it.
    #[test]
    fn to_lines_recovers_poisoned_plain_command() {
        let poisoned = comment("payload");
        poison(&poisoned);
        let mut c = MacroCommandsCollection::new();
        c.add(poisoned);
        assert_eq!(c.to_lines(), "COMMENT : payload\n");
    }

    fn play(path: &str) -> SharedCommand {
        Arc::new(Mutex::new(crate::commands::flow::PlayMacroCommand {
            filename: path.to_string(),
        }))
    }

    /// Unique temp folder for the PLAY MACRO anchoring tests (real
    /// files: anchoring is an existence check, a stub parser keyed
    /// by spelling cannot prove it). Caller removes it.
    fn anchor_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omr-play-macro-anchor-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_macro(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn real_parser_collection() -> MacroCommandsCollection {
        let mut c = MacroCommandsCollection::new();
        c.set_parser(FileMacroParser::new(|text: &str| {
            crate::mcr::parse_commands(text).unwrap_or_default()
        }));
        c
    }

    #[test]
    fn play_macro_relative_anchors_to_parent_folder() {
        // Parent + child in one folder, played from an unrelated
        // CWD: the sibling child must inline instead of silently
        // vanishing (the old CWD-only resolution), and a nested
        // relative PLAY MACRO anchors to the child's own folder,
        // not the top parent's (the `wrong` decoy) or the CWD.
        let root = anchor_temp_dir("sibling");
        write_macro(&root.join("sub/child.mcr"), "PLAY MACRO : grand.mcr\n");
        write_macro(&root.join("sub/grand.mcr"), "LABEL : grand\n");
        write_macro(&root.join("grand.mcr"), "LABEL : wrong\n");

        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&root.join("main.mcr")));
        c.add(play("sub/child.mcr"));
        // PLAY MACRO, PLAY MACRO#ext1, LABEL grand#ext2.
        assert_eq!(c.len(), 3);
        assert!(
            c.label_index("grand#ext2#2\0").is_some(),
            "{:?}",
            c.to_lines()
        );
        assert!(c.label_index("wrong#ext2#2\0").is_none());

        // Backslash spelling of the same sibling resolves too.
        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&root.join("main.mcr")));
        c.add(play(r"sub\child.mcr"));
        assert_eq!(c.len(), 3);
        assert!(c.label_index("grand#ext2#2\0").is_some());

        // No anchor (unsaved document): the relative child is not
        // found from this CWD and stays silently unexpanded — the
        // optional-child leniency is unchanged.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = real_parser_collection();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.add(play("sub/child.mcr"));
        assert_eq!(c.len(), 1);
        assert!(warnings.lock().unwrap().is_empty());

        // Anchored but missing in both places: still silent.
        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&root.join("main.mcr")));
        c.add(play("no-such-child.mcr"));
        assert_eq!(c.len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_macro_relative_falls_back_to_cwd() {
        // Child NOT beside the parent but reachable from the CWD:
        // macros authored around CWD resolution keep working. The
        // CWD-relative spelling is computed from the real CWD so
        // the test never mutates process state.
        let root = anchor_temp_dir("fallback");
        write_macro(
            &root.join("elsewhere/child.mcr"),
            "PLAY MACRO : grand.mcr\n",
        );
        write_macro(&root.join("elsewhere/grand.mcr"), "LABEL : grand\n");
        let cwd = std::env::current_dir().unwrap();
        let mut rel = PathBuf::new();
        for _ in cwd.components() {
            rel.push("..");
        }
        rel.push(root.strip_prefix("/").unwrap_or(&root));
        rel.push("elsewhere/child.mcr");
        let rel = rel.to_string_lossy().into_owned();

        let mut c = real_parser_collection();
        // Anchor folder exists but holds no such child. It is far
        // deeper than the CWD, so the anchored candidate (the
        // `..`-laden relative spelling joined onto it) cannot
        // traverse back out to the real file — only the CWD
        // fallback can find it.
        let deep = root.join("a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/main.mcr");
        c.set_play_macro_anchor_file(Some(&deep));
        c.add(play(&rel));
        // The CWD-found child's own nested relative row anchors to
        // the child's folder (`elsewhere/`), so grand inlines too.
        assert_eq!(c.len(), 3, "{:?}", c.to_lines());
        assert!(c.label_index("grand#ext2#2\0").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_macro_anchor_survives_playback_collection_and_clear() {
        // The document collection carries the anchor; the per-play
        // collection inherits it, and `clear` (document re-sync)
        // does not drop it.
        let root = anchor_temp_dir("inherit");
        write_macro(&root.join("child.mcr"), "LABEL : inner\n");

        let mut doc = real_parser_collection();
        doc.set_inline_play_macro(false);
        doc.set_play_macro_anchor_file(Some(&root.join("main.mcr")));
        doc.add(play("child.mcr"));
        let slice: Vec<SharedCommand> = doc.commands().to_vec();
        let playback = doc.playback_collection(&slice);
        assert_eq!(playback.len(), 2);
        assert!(playback.label_index("inner#ext1#1\0").is_some());

        doc.clear();
        doc.set_inline_play_macro(true);
        doc.add(play("child.mcr"));
        assert_eq!(doc.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_macro_cycle_back_to_top_level_file_is_truncated() {
        // Regression: the cycle guard only tracked files reached
        // through a PLAY MACRO row, so the top-level macro itself
        // was not on the import stack. A macro playing itself (or
        // a child playing the top-level macro back) inlined the
        // top-level body a second time — its side effects ran
        // twice — before the guard noticed the cycle one level
        // deeper. The anchored top-level file seeds the stack, so
        // the cycle truncates at the row that closes it.
        let root = anchor_temp_dir("top-cycle");
        write_macro(
            &root.join("main.mcr"),
            "PLAY MACRO : main.mcr\nLABEL : body\n",
        );
        write_macro(&root.join("a.mcr"), "PLAY MACRO : b.mcr\nLABEL : in-a\n");
        write_macro(&root.join("b.mcr"), "PLAY MACRO : a.mcr\nLABEL : in-b\n");

        // Self-reference: the top-level rows are PLAY MACRO + LABEL;
        // the PLAY MACRO row must not inline the file again.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        let mut c = real_parser_collection();
        c.set_message_handler(move |msg| w.lock().unwrap().push(msg.to_string()));
        c.set_play_macro_anchor_file(Some(&root.join("main.mcr")));
        c.add(play("main.mcr"));
        c.add(label("body"));
        assert_eq!(c.len(), 2, "{:?}", c.to_lines());
        assert_eq!(c.imported_commands_counter(), 0);
        {
            let w = warnings.lock().unwrap();
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].contains("cycle"), "{}", w[0]);
        }

        // Mutual recursion from the top: a plays b, b plays a back.
        // b inlines once; its PLAY MACRO a row is kept but not
        // expanded, so a's body runs only as the top-level rows.
        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&root.join("a.mcr")));
        c.add(play("b.mcr"));
        c.add(label("in-a"));
        // 0 PLAY b, 1 PLAY a (kept, cycle), 2 LABEL in-b#ext1,
        // 3 LABEL in-a.
        assert_eq!(c.len(), 4, "{:?}", c.to_lines());
        assert!(c.label_index("in-b#ext1#1\0").is_some());
        assert_eq!(c.label_index("in-a"), Some(3));
        assert_eq!(c.imported_commands_counter(), 2);

        // Seeding is per top-level row, not a visited set: playing
        // the same child again from a later top-level row still
        // inlines it again.
        c.add(play("b.mcr"));
        assert_eq!(c.len(), 7, "{:?}", c.to_lines());
        assert!(c.label_index("in-b#ext2#2\0").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression: an anchor folder whose name is not valid UTF-8
    /// (a macro kept in such a folder, opened/launched by its
    /// verbatim path) could not be spelled through the `&str`-typed
    /// parser, so the anchored candidate was skipped and resolution
    /// fell back to the CWD — silently dropping the sibling child,
    /// or running a same-named CWD file instead. The nested row
    /// must re-anchor inside the same non-UTF-8 folder too.
    #[cfg(unix)]
    #[test]
    fn play_macro_relative_anchors_into_non_utf8_folder() {
        use std::os::unix::ffi::OsStrExt;
        let root = anchor_temp_dir("nonutf8");
        let folder = root.join(std::ffi::OsStr::from_bytes(b"macros-\xff"));
        write_macro(&folder.join("child.mcr"), "PLAY MACRO : grand.mcr\n");
        write_macro(&folder.join("grand.mcr"), "LABEL : grand\n");

        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&folder.join("main.mcr")));
        c.add(play("child.mcr"));
        assert_eq!(c.len(), 3, "{:?}", c.to_lines());
        assert!(
            c.label_index("grand#ext2#2\0").is_some(),
            "{:?}",
            c.to_lines()
        );

        // The trailing-separator heal joins onto the verbatim
        // anchor folder the same way.
        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&folder.join("main.mcr")));
        c.add(play("child.mcr/"));
        assert_eq!(c.len(), 3, "{:?}", c.to_lines());
        assert!(
            c.label_index("grand#ext2#2\0").is_some(),
            "{:?}",
            c.to_lines()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An absolute PLAY MACRO path names its own file: the anchor
    /// folder's same-named decoy must never shadow it. A parent
    /// reached through a symlinked folder anchors through the link
    /// (the folder the user opened the macro from), so its sibling
    /// child is found.
    #[cfg(unix)]
    #[test]
    fn play_macro_absolute_path_and_symlinked_parent_folder() {
        let root = anchor_temp_dir("abs-symlink");
        write_macro(&root.join("elsewhere/child.mcr"), "LABEL : right\n");
        write_macro(&root.join("home/child.mcr"), "LABEL : wrong\n");

        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&root.join("home/main.mcr")));
        c.add(play(&root.join("elsewhere/child.mcr").to_string_lossy()));
        assert_eq!(c.len(), 2, "{:?}", c.to_lines());
        assert!(c.label_index("right#ext1#1\0").is_some());
        assert!(c.label_index("wrong#ext1#1\0").is_none());

        std::os::unix::fs::symlink(root.join("home"), root.join("link")).unwrap();
        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&root.join("link/main.mcr")));
        c.add(play("child.mcr"));
        assert_eq!(c.len(), 2, "{:?}", c.to_lines());
        assert!(c.label_index("wrong#ext1#1\0").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_macro_anchored_trailing_separator_spellings_inline_child() {
        // Regression: the read-side trailing-separator heal covered
        // the CWD spelling, but an anchored sibling spelled
        // `child.mcr/` still missed — the anchored candidate
        // stat'ed as ENOTDIR and resolution fell through to a CWD
        // spelling naming nothing, so the child beside the parent
        // silently never played. The anchored candidates need the
        // same heal, in the same order.
        let root = anchor_temp_dir("trailsep");
        let home = root.join("home");
        write_macro(
            &home.join("child.mcr"),
            "PLAY MACRO : grand.mcr\nLABEL : inner\n",
        );
        write_macro(&home.join("grand.mcr"), "LABEL : grand\n");
        write_macro(&home.join("sub2/child2.mcr"), "LABEL : inner2\n");
        std::fs::create_dir_all(home.join("sub")).unwrap();

        // Every spelling of the sibling child inlines it, and the
        // child's own nested row still re-anchors beside the child.
        for spelling in [
            "child.mcr/",
            "child.mcr/.",
            "child.mcr//",
            "child.mcr/./",
            "./child.mcr/",
            "./child.mcr/.",
            "../home/child.mcr/",
            "sub/../child.mcr/",
            "\"child.mcr/\"",
            " child.mcr/ ",
        ] {
            let mut c = real_parser_collection();
            c.set_play_macro_anchor_file(Some(&home.join("main.mcr")));
            c.add(play(spelling));
            assert_eq!(c.len(), 4, "{spelling:?}: {:?}", c.to_lines());
            assert!(c.label_index("grand#ext2#2\0").is_some(), "{spelling:?}");
            assert!(c.label_index("inner#ext2#1\0").is_some(), "{spelling:?}");
        }

        // Windows-separator spelling with a trailing backslash.
        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&home.join("main.mcr")));
        c.add(play(r"sub2\child2.mcr\"));
        assert_eq!(c.len(), 2, "{:?}", c.to_lines());
        assert!(c.label_index("inner2#ext1#1\0").is_some());

        // An absolute trailing-separator spelling names its own
        // file (already healed on the CWD path) and is not
        // re-anchored, quoted or padded paste spelling included.
        let absolute = format!("{}/", home.join("child.mcr").display());
        for spelling in [
            absolute.clone(),
            format!("\"{absolute}\""),
            format!(" {absolute} "),
        ] {
            let mut c = real_parser_collection();
            c.set_play_macro_anchor_file(Some(&root.join("elsewhere/main.mcr")));
            c.add(play(&spelling));
            assert_eq!(c.len(), 4, "{spelling:?}: {:?}", c.to_lines());
            assert!(c.label_index("inner#ext2#1\0").is_some(), "{spelling:?}");
        }

        // Missing, root and navigation-only spellings inline
        // nothing: healing must not invent a child from `..`, `.`
        // or a root, and `child.mcr/..` is not a healable spelling.
        for spelling in [
            "nope.mcr/",
            "nope.mcr/.",
            "child.mcr/..",
            ".",
            "..",
            "./",
            "../",
            "/",
            "//",
            "/.",
            "sub/",
            "sub/.",
        ] {
            let mut c = real_parser_collection();
            c.set_play_macro_anchor_file(Some(&home.join("main.mcr")));
            c.add(play(spelling));
            assert_eq!(c.len(), 1, "{spelling:?}: {:?}", c.to_lines());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A directory (or a symlink to one) beside the parent is not a
    /// macro file, however it is spelled; a symlink to a real child
    /// file spelled with a trailing separator still inlines, and a
    /// dangling symlink inlines nothing.
    #[cfg(unix)]
    #[test]
    fn play_macro_anchored_directory_and_symlink_spellings() {
        let root = anchor_temp_dir("trailsep-dir");
        let home = root.join("home");
        write_macro(&home.join("child.mcr"), "LABEL : inner\n");
        std::fs::create_dir_all(home.join("dir.mcr")).unwrap();
        std::os::unix::fs::symlink(home.join("dir.mcr"), home.join("linkdir.mcr")).unwrap();
        std::os::unix::fs::symlink(home.join("child.mcr"), home.join("linkfile.mcr")).unwrap();
        std::os::unix::fs::symlink(home.join("gone.mcr"), home.join("dangling.mcr")).unwrap();

        for spelling in [
            "dir.mcr",
            "dir.mcr/",
            "dir.mcr/.",
            "linkdir.mcr",
            "linkdir.mcr/",
            "linkdir.mcr/.",
            "dangling.mcr",
            "dangling.mcr/",
        ] {
            let mut c = real_parser_collection();
            c.set_play_macro_anchor_file(Some(&home.join("main.mcr")));
            c.add(play(spelling));
            assert_eq!(c.len(), 1, "{spelling:?}: {:?}", c.to_lines());
        }

        let mut c = real_parser_collection();
        c.set_play_macro_anchor_file(Some(&home.join("main.mcr")));
        c.add(play("linkfile.mcr/"));
        assert_eq!(c.len(), 2, "{:?}", c.to_lines());
        assert!(c.label_index("inner#ext1#1\0").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression: a non-file entry beside the parent (a directory,
    /// a dangling symlink, a symlink to a directory or device)
    /// anchored the relative path even though it can never be read
    /// as a macro, so a real child reachable from the CWD was
    /// silently shadowed and never played. Anchoring is documented
    /// to apply when a *file* exists beside the parent, with the
    /// CWD spelling as fallback otherwise — a directory or dangling
    /// link is not that file. A regular file (or a symlink to one)
    /// beside the parent still anchors.
    #[cfg(unix)]
    #[test]
    fn play_macro_non_file_beside_parent_does_not_shadow_cwd_fallback() {
        let root = anchor_temp_dir("nonfile-shadow");
        let home = root.join("home");
        std::fs::create_dir_all(home.join("dir.mcr")).unwrap();
        std::os::unix::fs::symlink(home.join("gone.mcr"), home.join("dangling.mcr")).unwrap();
        std::os::unix::fs::symlink(home.join("dir.mcr"), home.join("linkdir.mcr")).unwrap();
        std::os::unix::fs::symlink("/dev/null", home.join("device.mcr")).unwrap();
        write_macro(&home.join("real.mcr"), "LABEL : inner\n");
        std::os::unix::fs::symlink(home.join("real.mcr"), home.join("linkfile.mcr")).unwrap();

        for spelling in ["dir.mcr", "dangling.mcr", "linkdir.mcr", "device.mcr"] {
            assert_eq!(
                resolve_play_macro_path(spelling, Some(&home)),
                PathBuf::from(spelling),
                "{spelling:?} must fall back to the CWD spelling"
            );
        }
        for spelling in ["real.mcr", "linkfile.mcr"] {
            assert_eq!(
                resolve_play_macro_path(spelling, Some(&home)),
                home.join(spelling),
                "{spelling:?} must anchor beside the parent"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Literal backslash-named files beside the parent keep the
    /// read-side precedence: the exact spelling wins, a trailing
    /// `/` heals to the literal name before the translated sibling
    /// is considered, and a trailing `\` is a name character (the
    /// translated spelling heals instead), matching
    /// `macro_path::resolve_existing`.
    #[cfg(unix)]
    #[test]
    fn play_macro_anchored_literal_backslash_names_win() {
        let root = anchor_temp_dir("trailsep-literal");
        let home = root.join("home");
        write_macro(&home.join(r"sub\child.mcr"), "LABEL : literal\n");
        write_macro(&home.join("sub/child.mcr"), "LABEL : translated\n");
        write_macro(&home.join(r"child.mcr\"), "LABEL : trailing\n");
        write_macro(&home.join("child.mcr"), "LABEL : plain\n");

        for (spelling, label) in [
            (r"sub\child.mcr", "literal#ext1#1\0"),
            (r"sub\child.mcr/", "literal#ext1#1\0"),
            ("\"sub\\child.mcr/\"", "literal#ext1#1\0"),
            (r"sub\child.mcr\", "translated#ext1#1\0"),
            (r"child.mcr\", "trailing#ext1#1\0"),
            ("child.mcr/", "plain#ext1#1\0"),
        ] {
            let mut c = real_parser_collection();
            c.set_play_macro_anchor_file(Some(&home.join("main.mcr")));
            c.add(play(spelling));
            assert_eq!(c.len(), 2, "{spelling:?}: {:?}", c.to_lines());
            assert!(
                c.label_index(label).is_some(),
                "{spelling:?}: {:?}",
                c.to_lines()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
