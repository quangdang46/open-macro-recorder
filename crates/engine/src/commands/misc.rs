//! Misc / window / system / file / screen commands — ports of
//! `MessageBoxCommand`, `URLCommand`, `FileOpenCommand`, `DeleteFileCommand`,
//! `CopyFileCommand`, `ShutdownCommand`, `RASCommand`, `CloseWindowCommand`,
//! `SwitchToWindowCommand`, `MoveWindowCommand` and
//! `RunCSharpCommand`, `FindPixelCommand`, `FindImageCommand`
//!.
//!
//! Screen scanning delegates to `crate::screen_match` (the FindPixel /
//! FindImage helper ports shared with the IF commands in `commands_if`).

use std::path::Path;

use crate::command::{
    caption_nul_can_never_match, escape_text_last_field, escape_title_middle_field,
    is_dotnet_white, middle_field_needs_sacrificial_tail, parse_integer, parse_integer_saturating,
    parse_unsigned_integer, raw_last_field, window_caption_is_blank, CommandContext, CommandKind,
    MacroCommand, SharedCommand,
};
use crate::mcr::{self, CommandParser, MatchedLine};
use crate::primitives::{Rect, ShutdownType};
use crate::screen_match::{
    capture_with_cursor_park_located_stoppable, decode_needle_cached_stoppable,
    find_pixel_stoppable, get_bitmap_as_base64, image_search_region_raw_stoppable,
    is_decodable_image, search_bitmap_in_capture, set_cursor_to_match,
};

/// Window-title escape used by CLOSE/SWITCH/MOVE WINDOW — only `" : "` is
/// escaped (to `" :: "`); `{#crlf#}` is NOT special there (unlike
/// `escape_text`). The inverse is `mcr::unescape_title`.
fn escape_caption(s: &str) -> String {
    s.replace(" : ", " :: ")
}

/// Playback gate for the window commands: every edit dialog
/// rejects a blank caption, but a hand-edited macro file can
/// still carry one (`CLOSE WINDOW :  : 0`). Acting on it is
/// never right — the blank pattern matches an arbitrary titled
/// window (see the matcher guards), so CLOSE would close a
/// window the macro never named. Fail clearly before any
/// backend is touched, like the dial-up/VPN name gate. An
/// ignorable-only caption names nothing the same way (see
/// [`window_caption_is_blank`]): invisible in the list, it
/// matched no real title and the command silently did nothing
/// instead of erroring like the blank it looks like. A caption
/// whose literal NUL can never match (a middle field, so a
/// hand-edited file round-trips one) is refused the same way:
/// the dialogs reject it because no window title contains one,
/// so acting on it could only silently do nothing. A regex
/// that can match without the NUL (alternation, grouped,
/// optional or classed spelling) acts normally.
fn reject_unusable_window_caption(command: &str, caption: &str, treat_as_regex: bool) {
    if window_caption_is_blank(caption) {
        panic!("{command}: window caption is empty");
    }
    if caption_nul_can_never_match(caption, treat_as_regex) {
        panic!("{command}: window caption contains a NUL character");
    }
}

fn flag(b: bool) -> &'static str {
    if b {
        "1"
    } else {
        "0"
    }
}

// ---------- misc commands ----------

/// `MessageBoxCommand`.
pub struct MessageBoxCommand {
    pub message_text: String,
}

impl MacroCommand for MessageBoxCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // `TopMostMessageBox` is modal on the playback thread —
        // playback halts until the user clicks OK.
        //
        // W2-L3 resolved: the specified call is
        // `MessageBox.Show(text, "Message", MessageBoxButtons.OK,
        // MessageBoxIcon.Information, DefaultButton0,
        // MessageBoxOptions.DefaultDesktopOnly)`. The UI layer's
        // `ShowMessageModal` handler reproduces caption "Message" +
        // Information icon, and on Windows calls `MessageBoxW` with
        // `MB_DEFAULT_DESKTOP_ONLY` directly (rfd cannot express that
        // flag) — see `dialog_shell::message_box_command_dialog`.
        // Entry stop check like the other side-effecting misc
        // commands: a stop landing after the worker's boundary
        // check must not pop a blocking modal the user then has
        // to dismiss before the abort takes effect.
        if ctx.playback.is_stopped() {
            return None;
        }
        ctx.playback.show_message_blocking(&self.message_text);
        None
    }
    fn command_name(&self) -> &'static str {
        "MESSAGE BOX"
    }
    fn describe(&self) -> Vec<String> {
        vec!["MESSAGE BOX".to_string(), self.message_text.clone()]
    }
    fn to_line(&self) -> String {
        format!(
            "MESSAGE BOX : {}",
            escape_text_last_field(&self.message_text)
        )
    }

    // ---- EditMessageBoxForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::MessageBox(
            crate::command::MessageBoxDialogFields {
                message_text: self.message_text.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::MessageBox(f) = fields {
            self.message_text = f.message_text.clone();
        }
    }
}

/// `URLCommand` — file keyword is `OPEN WEBSITE`, display name `OPEN URL`.
pub struct UrlCommand {
    pub url: String,
}

impl MacroCommand for UrlCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // `Process.Start(URL)` throws on launch failure -> engine
        // error; `open_url_checked` surfaces the shell's failure code.
        // Stoppable form: a stop landing after the worker's
        // boundary check launches nothing, and a stop during the
        // launcher wait (seconds on Linux/macOS) abandons it
        // instead of holding playback finish for the full bound.
        // The entry check also covers hosts whose launch cannot
        // be polled (Windows `ShellExecuteW`).
        if ctx.playback.is_stopped() {
            return None;
        }
        // A hand-edited macro can carry an empty target or control
        // characters the edit dialog rejects: a NUL would truncate
        // the target at the Windows shell boundary and a tab inside
        // a URL is stripped by browsers, either way launching a
        // different target than the one shown. Fail like a launch
        // error instead. Scheme and local-path targets otherwise
        // stay unrestricted, as before.
        if let Some(e) = crate::macro_path::open_url_launch_error(&self.url) {
            panic!("could not open the address: {e}");
        }
        if let Err(e) = ctx
            .host
            .open_url_checked_stoppable(&self.url, &|| ctx.playback.is_stopped())
        {
            // Stop landing during the launcher wait, with the
            // launcher then exiting nonzero, must not pop the
            // playback error dialog for an abort the user asked
            // for — like the clipboard/VPN post-wait silence.
            // Name the address, like the unchecked log line and
            // the dialog's Test launch: the backend error alone
            // ("launcher exited with exit status: 1", "ShellExecute
            // failed (31)") identifies none of a macro's several
            // OPEN URL commands.
            if !ctx.playback.is_stopped() {
                panic!("could not open {}: {e}", self.url);
            }
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "OPEN URL"
    }
    fn describe(&self) -> Vec<String> {
        vec!["OPEN URL".to_string(), self.url.clone()]
    }
    fn to_line(&self) -> String {
        format!("OPEN WEBSITE : {}", raw_last_field(&self.url))
    }

    // ---- EditURLForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Url(
            crate::command::UrlDialogFields {
                url: self.url.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Url(f) = fields {
            self.url = f.url.clone();
        }
    }
}

/// `FileOpenCommand`.
pub struct FileOpenCommand {
    pub filename: String,
    pub arguments: String,
    pub run_as_administrator: bool,
}

impl MacroCommand for FileOpenCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // `try { Host.OpenFile?.Invoke(...) } catch { }` — a throwing
        // backend is swallowed silently and the command still counts as
        // executed (returns null; no "Error executing command" message).
        // Entry stop check like OPEN WEBSITE: no launch after abort.
        if ctx.playback.is_stopped() {
            return None;
        }
        let host = ctx.host;
        let playback = &*ctx.playback;
        let (path, args, admin) = (&self.filename, &self.arguments, self.run_as_administrator);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Stoppable form, like OPEN WEBSITE: no launch after a
            // stop that landed past the boundary check, and the
            // launcher/association waits abandon promptly on stop.
            host.open_file_stoppable(path, args, admin, &|| playback.is_stopped());
        }));
        None
    }
    fn command_name(&self) -> &'static str {
        "OPEN FILE"
    }
    fn describe(&self) -> Vec<String> {
        vec![
            "OPEN FILE".to_string(),
            self.filename.clone(),
            self.arguments.clone(),
        ]
    }
    fn to_line(&self) -> String {
        // A filename/arguments value ending in " :" only loads
        // with the following fields at their defaults; re-emit
        // that sacrificial form instead of a canonical tail that
        // would re-split the value on reload.
        if !self.run_as_administrator
            && middle_field_needs_sacrificial_tail(&self.arguments)
            && !self.filename.contains(" : ")
            && !self.filename.ends_with(" :")
        {
            return format!("OPEN FILE : {} : {} :", self.filename, self.arguments);
        }
        if self.arguments.is_empty()
            && !self.run_as_administrator
            && middle_field_needs_sacrificial_tail(&self.filename)
        {
            return format!("OPEN FILE : {} :", self.filename);
        }
        format!(
            "OPEN FILE : {} : {} : {}",
            self.filename,
            self.arguments,
            flag(self.run_as_administrator)
        )
    }

    // ---- EditFileOpenForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::FileOpen(
            crate::command::FileOpenDialogFields {
                filename: self.filename.clone(),
                arguments: self.arguments.clone(),
                run_as_administrator: self.run_as_administrator,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::FileOpen(f) = fields {
            self.filename = f.filename.clone();
            self.arguments = f.arguments.clone();
            self.run_as_administrator = f.run_as_administrator;
        }
    }
}

/// `DeleteFileCommand` — deletes an existing file entry; a missing
/// path or a real directory is a silent no-op. `File.Delete` throws
/// on failure (read-only/IO) which kills playback; this implementation
/// panics into the H1 catch-all so the error surfaces as the
/// "Error executing command" message instead of dying silently.
pub struct DeleteFileCommand {
    pub filename: String,
}

impl MacroCommand for DeleteFileCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // A stop landing just before DELETE FILE must not delete
        // after the abort (same boundary gate as COPY FILE and
        // SHUTDOWN); the unlink below is re-checked as the commit
        // point, and a stop after it is simply a completed delete.
        if ctx.playback.is_stopped() {
            return None;
        }
        let mut resolved = crate::macro_path::resolve_existing(&self.filename);
        // A trailing separator (`file.txt/`, `file.txt/.`, the
        // Windows-authored `sub\file.txt\`) names the same entry:
        // `resolve_existing` already heals it when the spelled
        // form names nothing, but a directory symlink spelled
        // that way (`dirlink//`) names its target directory, so
        // it survived though the plain spelling removes the
        // link. Heal the spelling before judging the entry; a
        // real directory and a missing path stay silent no-ops.
        let healed = crate::macro_path::heal_trailing_separator(resolved.as_ref());
        if healed.len() != resolved.len() {
            resolved = std::borrow::Cow::Owned(healed.to_string());
        }
        let path = Path::new(resolved.as_ref());
        // On Windows a reserved device name, an alternate data
        // stream (`file.txt:hidden` deletes only the stream) or a
        // trailing space/dot (stripped, so a different file is
        // deleted) never names the spelled file: refuse clearly
        // instead of reporting a delete that did not happen to
        // it. Off Windows these are ordinary names and stay legal.
        #[cfg(windows)]
        if let Some(reason) = crate::macro_path::windows_mangled_write_path(resolved.as_ref()) {
            // Stop landing during the path resolution above must
            // not surface this for a delete that never ran.
            if !ctx.playback.is_stopped() {
                panic!("{} {reason}", path.display());
            }
            return None;
        }
        // Judge the entry itself, not its target: `is_file` follows
        // links, so a dangling symlink or a symlink to a directory
        // silently survived even though `File.Delete` removes the
        // link. A real directory (not a link to one) stays a no-op.
        // Only a genuinely missing entry is a silent no-op: any
        // other stat failure (an unsearchable parent directory, a
        // symlink loop in a parent component, an over-long name)
        // means the delete did not happen, and swallowing it let
        // playback continue against the stale file as if the
        // command had succeeded.
        match std::fs::symlink_metadata(path) {
            Ok(md) => {
                // Stop landed during the stat: no delete, and no
                // read-only error for a delete that never ran.
                if ctx.playback.is_stopped() {
                    return None;
                }
                // A read-only regular file must error, not vanish:
                // `File.Delete` throws on one (see the struct doc),
                // and COPY FILE's writer likewise refuses a read-only
                // destination, but Unix `remove_file` only needs a
                // writable parent directory and happily unlinked the
                // protected file while reporting success. Judge the
                // entry itself: a symlink TO a read-only file is not
                // a regular file here, so removing the link (which
                // leaves the target untouched) still proceeds.
                if md.is_file() && md.permissions().readonly() && !ctx.playback.is_stopped() {
                    panic!("{} is read-only", path.display());
                }
                if !md.is_dir() && !ctx.playback.is_stopped() {
                    if let Err(e) = std::fs::remove_file(path) {
                        // A directory symlink on Windows needs the
                        // directory removal call; Unix unlinks it above.
                        // NotFound is the entry vanishing between the
                        // stat and the removal — already deleted. A
                        // stop landing during the removal attempt
                        // must neither retry through the fallback
                        // (deleting after the abort) nor surface the
                        // failure for the abort the user asked for.
                        if e.kind() != std::io::ErrorKind::NotFound
                            && !ctx.playback.is_stopped()
                            && !(md.file_type().is_symlink() && std::fs::remove_dir(path).is_ok())
                        {
                            // Name the path: the removal error is a
                            // bare OS error, which in a macro with
                            // several deletes identifies none of
                            // them (same naming as COPY FILE).
                            panic!("{}: {e}", path.display());
                        }
                    }
                }
            }
            Err(e) if is_missing_path_error(&e) => {}
            // Stop landing during the stat stays silent, like
            // the read-only gate above. Name the path, as at the
            // removal site above.
            Err(e) => {
                if !ctx.playback.is_stopped() {
                    panic!("{}: {e}", path.display());
                }
            }
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "DELETE FILE"
    }
    fn describe(&self) -> Vec<String> {
        vec!["DELETE FILE".to_string(), self.filename.clone()]
    }
    fn to_line(&self) -> String {
        format!("DELETE FILE : {}", raw_last_field(&self.filename))
    }

    // ---- EditDelFileForm dialog accessors (batch 2) ----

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

/// True when a stat failure only says "there is no such entry" —
/// the path itself or a parent component is missing, or a parent
/// component is a regular file, so the entry cannot exist. Every
/// other failure (permission, symlink loop, over-long name) means
/// the entry may well exist but could not be reached, which the
/// file commands surface instead of silently skipping their work.
fn is_missing_path_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// True when both paths resolve to the same existing file — via a
/// different spelling (`./a.txt` vs `a.txt`, `dir/../a.txt`), a symlink
/// destination pointing back at the source, or (Unix) a hard link.
/// A plain string comparison misses all of those, and `fs::copy` onto
/// the same inode truncates it before reading, silently emptying the
/// file and reporting success.
fn same_existing_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                return true;
            }
        }
    }
    false
}

/// `CopyFileCommand` — overwrites the destination when source != dest and
/// the source exists. Like DELETE FILE, copy failures surface through
/// the H1 catch-all instead of being swallowed silently.
pub struct CopyFileCommand {
    pub from_filename: String,
    pub to_filename: String,
}

impl MacroCommand for CopyFileCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop gate like DELETE FILE: the writer below polls
        // the stop flag too, but only once the source stat and the
        // destination checks have passed — a stop landing just
        // before COPY FILE still surfaced the unstatable-source
        // (or mangled-destination) error for a copy that never
        // ran, instead of aborting silently.
        if ctx.playback.is_stopped() {
            return None;
        }
        let from_resolved = crate::macro_path::resolve_existing(&self.from_filename);
        let to_resolved = crate::macro_path::resolve_for_write(&self.to_filename);
        let from = Path::new(from_resolved.as_ref());
        let to = Path::new(to_resolved.as_ref());
        if self.from_filename != self.to_filename {
            // A missing source (or a non-file one) stays a silent
            // no-op, but a source that cannot even be stat'ed for
            // another reason — unsearchable parent, symlink loop —
            // must surface like every other copy failure below:
            // `is_file` folded that into the missing case, so the
            // copy silently never happened and later commands ran
            // against the stale destination.
            match std::fs::metadata(from) {
                Ok(md) if md.is_file() => {
                    // On Windows a reserved device destination
                    // (`nul.txt`, `con`, `dir\com1\out.txt`), an
                    // alternate data stream (`out.txt:hidden`) or
                    // a trailing space/dot (stripped) never lands
                    // as the spelled file — the bytes go to a
                    // device or an invisible stream, or under a
                    // silently renamed file, while the copy
                    // reports success. Refuse clearly instead,
                    // including a mangled spelling of the source
                    // itself (`src.txt` onto `src.txt `), which
                    // the same-file no-op below would otherwise
                    // pass as success. Only once the copy would
                    // actually run, so a missing source stays a
                    // silent no-op; the source (a read) is never
                    // checked. Off Windows these are ordinary
                    // names.
                    #[cfg(windows)]
                    if let Some(reason) =
                        crate::macro_path::windows_mangled_write_path(to_resolved.as_ref())
                    {
                        // Stop landing during the source stat must
                        // not surface this for a copy that never ran.
                        if !ctx.playback.is_stopped() {
                            panic!("{} {reason}", to.display());
                        }
                        return None;
                    }
                    if same_existing_file(from, to) {
                        return None;
                    }
                    // Atomic tmp+rename copy, not `fs::copy`: a full disk
                    // mid-copy must not truncate the old destination into a
                    // torn prefix, and the destination keeps its own
                    // permissions instead of inheriting the source's.
                    // Stoppable form: a large copy polls the stop flag
                    // between chunks — a stop aborts it with the old
                    // destination intact (never a partial file counted
                    // as copied) instead of overwriting after the abort.
                    if let Err(e) =
                        crate::settings_store::copy_file_atomic_stoppable(from, to, &|| {
                            ctx.playback.is_stopped()
                        })
                    {
                        // A real IO failure racing a stop that
                        // landed while the writer was opening /
                        // streaming / syncing still returns `Err`
                        // (only the writer's own stop check turns
                        // into a silent abort); surfacing it would
                        // pop the error dialog for an abort the
                        // user asked for. Without a stop it
                        // surfaces exactly as before. Name both
                        // paths: the writer's error is a bare OS
                        // error, which in a macro with several
                        // copies identifies neither the copy nor
                        // the side that failed.
                        if !ctx.playback.is_stopped() {
                            panic!("{} -> {}: {e}", from.display(), to.display());
                        }
                    }
                }
                Ok(_) => {}
                Err(e) if is_missing_path_error(&e) => {}
                // Stop landing during the source stat stays
                // silent, like the entry gate.
                Err(e) => {
                    if !ctx.playback.is_stopped() {
                        panic!("{}: {e}", from.display());
                    }
                }
            }
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "COPY FILE"
    }
    fn describe(&self) -> Vec<String> {
        vec![
            "COPY FILE".to_string(),
            self.from_filename.clone(),
            self.to_filename.clone(),
        ]
    }
    fn to_line(&self) -> String {
        format!(
            "COPY FILE : {} : {}",
            self.from_filename,
            raw_last_field(&self.to_filename)
        )
    }

    // ---- EditCopyFileForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::CopyFile(
            crate::command::CopyFileDialogFields {
                from_filename: self.from_filename.clone(),
                to_filename: self.to_filename.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::CopyFile(f) = fields {
            self.from_filename = f.from_filename.clone();
            self.to_filename = f.to_filename.clone();
        }
    }
}

/// `ShutdownCommand` — the file stores the `ShutdownType` discriminant
/// (1=ShutDown 2=Reboot 3=LogOff 4=Lock); the host receives the specified behaviour
/// `ShutdownSystem` codes (1=shutdown 2=reboot 0=logout). `shut_type` is a
/// raw `i32` like the specified `(ShutdownType)int.Parse(...)` cast: out-of-range
/// values parse fine and are inert at playback (the specified `switch` has no
/// default arm).
pub struct ShutdownCommand {
    pub shut_type: i32,
}

impl Default for ShutdownCommand {
    fn default() -> Self {
        Self {
            shut_type: ShutdownType::ShutDown as i32,
        }
    }
}

impl MacroCommand for ShutdownCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Stoppable forms: a stop landing after the worker's
        // boundary check must not power the machine off, and the
        // helper-process wait (seconds on Linux/macOS) abandons
        // promptly on stop instead of holding playback finish.
        let is_stopped = || ctx.playback.is_stopped();
        // ShutdownType discriminants: 1=ShutDown 2=Reboot 3=LogOff 4=Lock.
        match self.shut_type {
            x if x == ShutdownType::LogOff as i32 => {
                ctx.host.shutdown_system_stoppable(0, &is_stopped)
            }
            x if x == ShutdownType::Reboot as i32 => {
                ctx.host.shutdown_system_stoppable(2, &is_stopped)
            }
            x if x == ShutdownType::ShutDown as i32 => {
                ctx.host.shutdown_system_stoppable(1, &is_stopped)
            }
            x if x == ShutdownType::Lock as i32 => ctx.host.lock_workstation_stoppable(&is_stopped),
            _ => {}
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "SHUTDOWN"
    }
    fn describe(&self) -> Vec<String> {
        // `ShutType.ToString()`: enum name for 1-4, the number otherwise.
        let name = match self.shut_type {
            x if x == ShutdownType::ShutDown as i32 => "ShutDown".to_string(),
            x if x == ShutdownType::Reboot as i32 => "Reboot".to_string(),
            x if x == ShutdownType::LogOff as i32 => "LogOff".to_string(),
            x if x == ShutdownType::Lock as i32 => "Lock".to_string(),
            x => x.to_string(),
        };
        vec!["SHUTDOWN".to_string(), name]
    }
    fn to_line(&self) -> String {
        format!("SHUTDOWN : {}", self.shut_type)
    }

    // ---- EditShutdownForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Shutdown(
            crate::command::ShutdownDialogFields {
                shut_type: self.shut_type,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Shutdown(f) = fields {
            self.shut_type = f.shut_type;
        }
    }
}

/// `RASCommand` — file keyword `RASCONNECT`, display name `DIAL-UP/VPN`.
pub struct RasCommand {
    pub connection_name: String,
}

impl MacroCommand for RasCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Stoppable form: no dial after an abort, and the ~65 s
        // activation wait abandons promptly (and silently) on
        // stop instead of holding playback — or surfacing a
        // playback error for an abort the user asked for.
        if ctx.playback.is_stopped() {
            return None;
        }
        // The edit dialog rejects a blank name, but a hand-edited
        // macro file can still carry one (or an embedded NUL).
        // Blank is the shared gate, not just empty: a name of only
        // zero-width / bidi-control / blank-placeholder chars
        // names no connection. Dialing it anyway is never right:
        // the helper tools fail with a cryptic message, and the
        // Windows dial dialog truncates at the NUL and would dial
        // the prefix — a different connection than the file
        // names. Fail clearly before any backend is touched.
        if window_caption_is_blank(&self.connection_name) {
            panic!("DIAL-UP/VPN: connection name is blank");
        }
        if self.connection_name.contains('\0') {
            panic!("DIAL-UP/VPN: connection name contains a NUL character");
        }
        ctx.host
            .connect_vpn_stoppable(&self.connection_name, &|| ctx.playback.is_stopped());
        None
    }
    fn command_name(&self) -> &'static str {
        "DIAL-UP/VPN"
    }
    fn describe(&self) -> Vec<String> {
        vec!["DIAL-UP/VPN".to_string(), self.connection_name.clone()]
    }
    fn to_line(&self) -> String {
        format!("RASCONNECT : {}", raw_last_field(&self.connection_name))
    }

    // ---- EditRasForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Ras(
            crate::command::RasDialogFields {
                connection_name: self.connection_name.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Ras(f) = fields {
            self.connection_name = f.connection_name.clone();
        }
    }
}

// ---------- window commands ----------

/// `CloseWindowCommand`.
pub struct CloseWindowCommand {
    pub window_caption: String,
    pub treat_as_regex: bool,
}

impl MacroCommand for CloseWindowCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check: no window operation (or warning
        // for one) after the user aborted playback.
        if ctx.playback.is_stopped() {
            return None;
        }
        reject_unusable_window_caption("CLOSE WINDOW", &self.window_caption, self.treat_as_regex);
        if self.treat_as_regex {
            crate::commands_if::warn_unsupported_window_regex(ctx.host, &self.window_caption);
            // Stop landing while the warning queued: the op must
            // not fire after the abort (the backend re-checks
            // again after its enumeration).
            if ctx.playback.is_stopped() {
                return None;
            }
        }
        ctx.host.close_window_by_title_stoppable(
            &self.window_caption,
            self.treat_as_regex,
            &|| ctx.playback.is_stopped(),
        );
        None
    }
    fn command_name(&self) -> &'static str {
        "CLOSE WINDOW"
    }
    fn describe(&self) -> Vec<String> {
        vec!["CLOSE WINDOW".to_string(), self.window_caption.clone()]
    }
    fn to_line(&self) -> String {
        let caption = escape_caption(&self.window_caption);
        // Caption ending in " :" (regex off is its load default):
        // sacrificial form, or the canonical tail re-splits it —
        // unless the written form unescapes to a different
        // caption (`a :: :` -> `a : :`), which the canonical
        // tail below reloads exact instead.
        if !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&caption)
            && crate::mcr::unescape_title(&caption) == self.window_caption
        {
            return format!("CLOSE WINDOW : {caption} :");
        }
        let line =
            |caption: &str| format!("CLOSE WINDOW : {caption} : {}", flag(self.treat_as_regex));
        let expected = crate::command::WindowCaptionDialogFields {
            window_caption: self.window_caption.clone(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.window_caption, |candidate| {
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

    // ---- EditCloseWindowForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WindowCaption(
            crate::command::WindowCaptionDialogFields {
                window_caption: self.window_caption.clone(),
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WindowCaption(f) = fields {
            self.window_caption = f.window_caption.clone();
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

/// `SwitchToWindowCommand`.
pub struct SwitchToWindowCommand {
    pub window_caption: String,
    pub treat_as_regex: bool,
}

impl MacroCommand for SwitchToWindowCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check: no window operation (or warning
        // for one) after the user aborted playback.
        if ctx.playback.is_stopped() {
            return None;
        }
        reject_unusable_window_caption(
            "SWITCH TO WINDOW",
            &self.window_caption,
            self.treat_as_regex,
        );
        if self.treat_as_regex {
            crate::commands_if::warn_unsupported_window_regex(ctx.host, &self.window_caption);
            // Stop landing while the warning queued: the op must
            // not fire after the abort (the backend re-checks
            // again after its enumeration).
            if ctx.playback.is_stopped() {
                return None;
            }
        }
        ctx.host.switch_to_window_by_title_stoppable(
            &self.window_caption,
            self.treat_as_regex,
            &|| ctx.playback.is_stopped(),
        );
        None
    }
    fn command_name(&self) -> &'static str {
        "SWITCH TO WINDOW"
    }
    fn describe(&self) -> Vec<String> {
        vec!["SWITCH TO WINDOW".to_string(), self.window_caption.clone()]
    }
    fn to_line(&self) -> String {
        let caption = escape_caption(&self.window_caption);
        // Caption ending in " :" (regex off is its load default):
        // sacrificial form, or the canonical tail re-splits it —
        // unless the written form unescapes to a different
        // caption (`a :: :` -> `a : :`), which the canonical
        // tail below reloads exact instead.
        if !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&caption)
            && crate::mcr::unescape_title(&caption) == self.window_caption
        {
            return format!("SWITCH TO WINDOW : {caption} :");
        }
        let line = |caption: &str| {
            format!(
                "SWITCH TO WINDOW : {caption} : {}",
                flag(self.treat_as_regex)
            )
        };
        let expected = crate::command::WindowCaptionDialogFields {
            window_caption: self.window_caption.clone(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.window_caption, |candidate| {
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

    // ---- EditSwitchToWindowForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WindowCaption(
            crate::command::WindowCaptionDialogFields {
                window_caption: self.window_caption.clone(),
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WindowCaption(f) = fields {
            self.window_caption = f.window_caption.clone();
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

/// `MoveWindowCommand`.
///
/// StateCode quirk preserved verbatim: the file stores 0=Normal
/// 1=Maximized 2=Minimized (`StateCode` getter/setter swap the file
/// codes 1<->2 into `FormWindowState` 1=Minimized/2=Maximized), so the
/// value passed to `set_window_rect_by_title` is the *swapped* one
/// (file 1 -> state 2, file 2 -> state 1). `to_line` writes the file code
/// back via `state_code()`, so the swap round-trips losslessly.
pub struct MoveWindowCommand {
    pub window_caption: String,
    pub treat_as_regex: bool,
    /// Stored state — the swapped value handed to the host
    /// (`State` field).
    pub state: i32,
    /// File rect `L : T : W : H` decoded to edges.
    pub rect: Rect,
}

impl MoveWindowCommand {
    /// File-format state code (`StateCode` getter): maps the stored
    /// swapped `state` back to 0/1/2.
    pub fn state_code(&self) -> i32 {
        match self.state {
            1 => 2,
            2 => 1,
            _ => 0,
        }
    }

    /// File-format state code setter (`StateCode` setter): stores the
    /// swapped value.
    pub fn set_state_code(&mut self, code: i32) {
        self.state = match code {
            2 => 1,
            1 => 2,
            _ => 0,
        };
    }
}

/// Playback clamp for the MOVE WINDOW rect, matching the edit
/// dialog's field ranges (position ±100000, size 0..=100000 with
/// zero rejected for the Normal state). The dialog cannot produce
/// anything wider, but a hand-edited file can carry i32 extremes:
/// unclamped, those reach the platform calls raw — X11 truncates
/// coordinates/sizes to its 16-bit wire fields (a width of
/// 2_000_000_000 landed as 37888), and a negative or zero size
/// makes the resize leg fail or collapse the window instead of
/// moving it. The stored rect is untouched, so the file still
/// round-trips verbatim; only the applied rect is clamped. Size
/// clamps to 1..=100000 (the dialog's non-zero rule), position to
/// ±100000 (far beyond any virtual-screen extent).
fn clamp_move_window_rect(rect: Rect) -> Rect {
    let left = rect.left.clamp(-100_000, 100_000);
    let top = rect.top.clamp(-100_000, 100_000);
    let width = rect.width().clamp(1, 100_000);
    let height = rect.height().clamp(1, 100_000);
    Rect::new(left, top, left + width, top + height)
}

impl MacroCommand for MoveWindowCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check: no window operation (or warning
        // for one) after the user aborted playback.
        if ctx.playback.is_stopped() {
            return None;
        }
        reject_unusable_window_caption("MOVE WINDOW", &self.window_caption, self.treat_as_regex);
        // Specified: ShowWindow(state) always; the rect is applied
        // (ResizeWindowByCaption) only when State == Normal (0).
        let rect = if self.state == 0 {
            Some(clamp_move_window_rect(self.rect))
        } else {
            None
        };
        if self.treat_as_regex {
            crate::commands_if::warn_unsupported_window_regex(ctx.host, &self.window_caption);
            // Stop landing while the warning queued: the op must
            // not fire after the abort (the backend re-checks
            // again after its enumeration).
            if ctx.playback.is_stopped() {
                return None;
            }
        }
        ctx.host.set_window_rect_by_title_stoppable(
            &self.window_caption,
            self.treat_as_regex,
            self.state,
            rect,
            &|| ctx.playback.is_stopped(),
        );
        None
    }
    fn command_name(&self) -> &'static str {
        "MOVE WINDOW"
    }
    fn describe(&self) -> Vec<String> {
        vec![
            "MOVE WINDOW".to_string(),
            self.window_caption.clone(),
            format!(
                "{} : {} : {} : {}",
                self.rect.left,
                self.rect.top,
                self.rect.width(),
                self.rect.height()
            ),
        ]
    }
    fn to_line(&self) -> String {
        let line = |caption: &str| {
            format!(
                "MOVE WINDOW : {} : {} : {} : {} : {} : {} : {}",
                caption,
                flag(self.treat_as_regex),
                self.state_code(),
                self.rect.left,
                self.rect.top,
                self.rect.width(),
                self.rect.height()
            )
        };
        let expected = crate::command::MoveWindowDialogFields {
            window_caption: self.window_caption.clone(),
            treat_as_regex: self.treat_as_regex,
            // The file state code normalizes any other stored
            // state to normal on reload.
            state: if matches!(self.state, 1 | 2) {
                self.state
            } else {
                0
            },
            rect: self.rect,
        };
        let caption = escape_title_middle_field(&self.window_caption, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::MoveWindow(f)) if f == expected
                    )
            })
        });
        line(&caption)
    }

    // ---- EditMoveWndForm dialog accessors (batch 2) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::MoveWindow(
            crate::command::MoveWindowDialogFields {
                window_caption: self.window_caption.clone(),
                treat_as_regex: self.treat_as_regex,
                state: self.state,
                rect: self.rect,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::MoveWindow(f) = fields {
            self.window_caption = f.window_caption.clone();
            self.treat_as_regex = f.treat_as_regex;
            self.state = f.state;
            self.rect = f.rect;
        }
    }
}

// ---------- screen commands ----------

/// `FindPixelCommand`.
pub struct FindPixelCommand {
    /// `0xRRGGBB`.
    pub color: u32,
    pub foreground_window_only: bool,
    pub search_in_rect: bool,
    /// File field order on disk is `T : L : B : R`; stored as edges.
    pub rectangle_to_search_in: Rect,
}

impl MacroCommand for FindPixelCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        if let Some((x, y)) = find_pixel_stoppable(
            self.color,
            self.foreground_window_only,
            self.search_in_rect,
            self.rectangle_to_search_in,
            ctx.host,
            Some(&*ctx.playback),
        ) {
            // Stop pressed while the capture was in flight (a portal
            // frame wait can block for seconds) must not yank the
            // cursor after the user aborted playback — FIND/IF IMAGE
            // get this from search_bitmap's per-row stop check, but
            // the pixel scan has none.
            if !ctx.playback.is_stopped() {
                ctx.host.set_cursor_pos(x, y);
            }
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "FIND PIXEL"
    }
    fn describe(&self) -> Vec<String> {
        vec!["FIND PIXEL".to_string(), format!("{:06X}", self.color)]
    }
    fn to_line(&self) -> String {
        let r = self.rectangle_to_search_in;
        format!(
            "FIND PIXEL : {} : {} : {} : {} : {} : {} : {}",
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
        CommandKind::FindPixel
    }
    fn screen_search(&self) -> bool {
        true
    }

    // ---- EditFindPixelForm dialog accessors (ENG-8) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::FindPixel(
            crate::command::FindPixelDialogFields {
                color: self.color,
                foreground_window_only: self.foreground_window_only,
                search_in_rect: self.search_in_rect,
                rectangle_to_search_in: self.rectangle_to_search_in,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::FindPixel(f) = fields {
            self.color = f.color;
            self.foreground_window_only = f.foreground_window_only;
            self.search_in_rect = f.search_in_rect;
            self.rectangle_to_search_in = f.rectangle_to_search_in;
        }
    }
}

/// `FindImageCommand` — payload is base64-encoded image bytes (BMP on
/// disk). `image_bytes: None` mirrors the specified `ImageBytes == null` path.
#[derive(Default)]
pub struct FindImageCommand {
    pub image_bytes: Option<Vec<u8>>,
    pub foreground_window_only: bool,
    pub similarity: i32,
    /// `L;T;W;H` region decoded to edges; `None` = whole screen.
    pub search_region: Option<Rect>,
}

impl FindImageCommand {
    /// UI/dialog-path variant: the reference
    /// `FindImageCommand(string)`/`IfImageCommand(string)` ctors have NO
    /// try/catch — `Convert.FromBase64String`/`Image.FromStream` throw and
    /// abort the whole `.mcr` load (the parse path uses
    /// [`Self::try_from_base64`] for that). This lenient variant exists
    /// only for dialog drafts where a bad payload must not crash;
    /// invalid base64 yields `image_bytes: None`.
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
            ..Self::default()
        }
    }

    /// Parse-path variant: `FindImageCommand(string)` has **no**
    /// try/catch — `Convert.FromBase64String` and `Image.FromStream` throw,
    /// aborting the whole `.mcr` load. Surface that as `Err`.
    pub fn try_from_base64(base64_image: &str) -> Result<Self, String> {
        if base64_image.is_empty() {
            return Ok(Self::default());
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
            ..Self::default()
        })
    }
}

impl MacroCommand for FindImageCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        if ctx.playback.is_stopped() {
            return None;
        }
        let bytes = self.image_bytes.as_deref()?;
        // C# checks `ImageToFind == null` FIRST and returns before any
        // capture: decode the needle before
        // the region/cursor-park/capture below, so an undecodable
        // payload (only reachable via the lenient UI-draft path — the
        // parse path rejects it in `try_from_base64`) no-ops with no
        // side-effects (w8-screen-image finding #6, ENG-4).
        // Cached needle decode (bead open-recorder-rs-fci): the specified ctor
        // decodes `ImageToFind` once; `decode_needle_cached` keys the
        // RGB24 decode by payload bytes.
        // Stoppable decode: stop landing mid-decode (large
        // metafile/raster needle) aborts here, before any
        // region/cursor-park/capture side effect.
        let small = decode_needle_cached_stoppable(bytes, Some(&*ctx.playback))?;
        // Region per `FindImageCommand.ProcessCommand`: foreground-window
        // rect or explicit region/full screen. The UNCLAMPED rect is what
        // C# hands to `GetScreenshotFromRect` — the cursor-park check, the
        // possible 200 ms pause, the capture AND the bitmap search all run
        // on the raw rect, including secondary-monitor and negative-origin
        // regions: `Graphics.CopyFromScreen` operates in virtual-screen
        // coordinates, so `BitBlt`/`CGWindowListCreateImage` capture them
        // natively (audit w8-multimonitor F1 — the old primary-screen
        // clamp made secondary-monitor searches unmatchable and diverged
        // from the unclamped `IF IMAGE` path). `image_search_region_raw`'s
        // `None` is the PORT's deliberate no-foreground-window early-out
        // (internal notes BI1) — the reference behaviour has no such check;
        // a failed `GetWindowRect` still yields a 1×1 capture+search.
        let region = image_search_region_raw_stoppable(
            self.foreground_window_only,
            self.search_region,
            ctx.host,
            Some(&*ctx.playback),
        )?;
        // Origin-aware capture (bead open-recorder-rs-74h): the located
        // variant reports the buffer's true global origin so a backend
        // that clamps/shifts (macOS monitor-union) still lands the
        // cursor on the match — internal notes BH1(a) residual closed.
        let cap =
            capture_with_cursor_park_located_stoppable(region, ctx.host, Some(&*ctx.playback))?;
        if let Some(found) = search_bitmap_in_capture(
            small.as_ref(),
            &cap,
            ctx.host,
            self.similarity,
            Some(&*ctx.playback),
        ) {
            // Same stop guard as FIND PIXEL: search_bitmap checks the
            // stop flag per row, but a stop landing during the final
            // row (or right after the search) must not move the
            // cursor after abort.
            if !ctx.playback.is_stopped() {
                set_cursor_to_match(found, (cap.origin_x, cap.origin_y), ctx.host);
            }
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "FIND IMAGE"
    }
    fn describe(&self) -> Vec<String> {
        vec!["FIND IMAGE".to_string()]
    }
    fn to_line(&self) -> String {
        // `GetBitmapAsBase64` re-encodes ImageBytes to a canonical BMP;
        // `get_bitmap_as_base64` does the same via the `image` crate.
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
            "FIND IMAGE : {} : {} : {} : {}",
            b64,
            flag(self.foreground_window_only),
            self.similarity,
            region
        )
    }
    fn kind(&self) -> CommandKind {
        CommandKind::FindImage
    }
    fn screen_search(&self) -> bool {
        true
    }

    // ---- EditFindImageForm dialog accessors (ENG-8) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::FindImage(
            crate::command::FindImageDialogFields {
                image_bytes: self.image_bytes.clone(),
                foreground_window_only: self.foreground_window_only,
                similarity: self.similarity,
                search_region: self.search_region,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::FindImage(f) = fields {
            self.image_bytes = f.image_bytes.clone();
            self.foreground_window_only = f.foreground_window_only;
            self.similarity = f.similarity;
            self.search_region = f.search_region;
        }
    }
}

/// `RunCSharpCommand` — per docs/internal design notes (A1) the command parses,
/// serializes and edits 1:1. At playback it now EXECUTES the payload when
/// a .NET SDK is present (`crate::csharp_runner`: throwaway project
/// built + run via a `dotnet` subprocess, compile errors reported as
/// `"Line N: msg"` through `ShowMessage` like the specified behaviour); without a
/// usable `dotnet` it surfaces an error through `ShowMessage` — the same
/// channel the specified behaviour uses for compile failures — instead of executing.
pub struct RunCSharpCommand {
    pub csharp_code: String,
}

/// Verbatim default template from `RunCSharpCommand()`'s C# constructor.
pub const DEFAULT_CSHARP_CODE: &str = "public class Program\r\n{\r\n\tpublic static void Main()\r\n\t{\r\n\t\tSystem.Windows.Forms.MessageBox.Show(\"test\");\r\n\t}\r\n}";

/// Message shown at playback — styled like the specified
/// `"Line N: msg"` compile-error report.
pub const RUN_CSHARP_UNSUPPORTED_MESSAGE: &str =
    "Line 1: RUN CSHARP execution is not supported in this build";

impl Default for RunCSharpCommand {
    fn default() -> Self {
        Self {
            csharp_code: DEFAULT_CSHARP_CODE.to_string(),
        }
    }
}

/// The dialog text for one `RUN CSHARP` outcome, or `None` when
/// nothing surfaces. A stop that has already landed suppresses
/// every failure dialog: `run_csharp` reports `Stopped` when its
/// own poll observes the stop, but a failure verdict can still
/// arrive as the stop lands — the probe/build/run child exits
/// nonzero inside the poll interval, a ready output tail is
/// collected during the post-exit drain, or a timeout kill
/// finishes after the user pressed stop — and popping the error
/// dialog then reports an abort the user asked for, like the
/// OPEN URL / clipboard post-wait silence. Failures with no stop
/// surface exactly as before.
fn run_csharp_dialog_message(
    outcome: crate::csharp_runner::RunCSharpOutcome,
    is_stopped: bool,
) -> Option<String> {
    use crate::csharp_runner::RunCSharpOutcome;
    if is_stopped {
        return None;
    }
    match outcome {
        RunCSharpOutcome::Executed | RunCSharpOutcome::Stopped => None,
        RunCSharpOutcome::CompileError(msg) | RunCSharpOutcome::Error(msg) => Some(msg),
        RunCSharpOutcome::DotnetMissing => Some(RUN_CSHARP_UNSUPPORTED_MESSAGE.to_string()),
        RunCSharpOutcome::NonZeroExit(code, detail) => {
            // Include the stderr tail (unhandled exception) —
            // a bare exit code tells the user nothing about
            // what their script threw.
            Some(if detail.is_empty() {
                format!("RUN CSHARP exited with code {code}")
            } else {
                format!("RUN CSHARP exited with code {code}\n{detail}")
            })
        }
    }
}

impl MacroCommand for RunCSharpCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // `RUN CSHARP` executes via a `dotnet` subprocess when an SDK is
        // present (internal notes A1); every failure mode reports through
        // `ShowMessage` — the specified own compile-failure channel —
        // and playback continues at the next command.
        let outcome =
            crate::csharp_runner::run_csharp(&self.csharp_code, &|| ctx.playback.is_stopped());
        // Re-check the stop flag after the (potentially minutes
        // long) probe/build/run waits, not just inside them: see
        // `run_csharp_dialog_message`.
        if let Some(msg) = run_csharp_dialog_message(outcome, ctx.playback.is_stopped()) {
            // `MessageBox.Show(text)` — single-arg overload, app caption.
            ctx.playback.show_message_captioned(&msg, "Macro Recorder");
        }
        None
    }
    fn command_name(&self) -> &'static str {
        "RUN CSHARP"
    }
    fn describe(&self) -> Vec<String> {
        vec!["RUN CSHARP".to_string()]
    }
    fn to_line(&self) -> String {
        // Only {#crlf#} escaping — " :: " must survive literally.
        format!(
            "RUN CSHARP : {}",
            raw_last_field(&self.csharp_code.replace('\n', "{#crlf#}").replace('\r', ""),)
        )
    }

    // ---- EditCSharpForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::RunCSharp(
            crate::command::RunCSharpDialogFields {
                csharp_code: self.csharp_code.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::RunCSharp(f) = fields {
            self.csharp_code = f.csharp_code.clone();
        }
    }
}

// ---------- .mcr parsing (mcr::CommandParser) ----------

/// `CreateFromCommandString` coverage for this module's keywords — the
/// `fields[0]` half of the specified `switch (array[0])`. Field access mirrors the
/// `array[n]` indexing: a missing field is a parse error (the specified throw),
/// while optional trailing fields use `fields.get(n)` like the specified
/// `array.Length > n` guards.
pub struct MiscCommandParser;

pub(crate) fn field<'a>(fields: &[&'a str], i: usize) -> Result<&'a str, String> {
    fields
        .get(i)
        .copied()
        .ok_or_else(|| format!("array[{i}] out of range"))
}

/// `int.Parse`/`uint.Parse` equivalent — the shared .NET
/// `NumberStyles.Integer` grammar in [`parse_integer`] /
/// [`parse_unsigned_integer`]: IsWhite-only padding (NBSP/em-space
/// padding is junk, unlike Rust `trim()`), trailing-NUL compat, a
/// sign, and leading zeros judged by value however long the run.
/// Anything else (including `NaN`/`Infinity`/`1e999` spellings in an
/// integer field) is a parse error, never a silent 0.
pub(crate) fn parse_int(s: &str) -> Result<i32, String> {
    parse_integer(s)
        .map(|v| v as i32)
        .ok_or_else(|| format!("int.Parse(`{s}`)"))
}

/// [`parse_integer_saturating`] for the `i64`-stored count fields:
/// same grammar as [`parse_int`], but an out-of-range magnitude
/// saturates instead of aborting the load (see that function).
pub(crate) fn parse_int64_saturating(s: &str) -> Result<i64, String> {
    parse_integer_saturating(s).ok_or_else(|| format!("int.Parse(`{s}`)"))
}

pub(crate) fn parse_uint(s: &str) -> Result<u32, String> {
    // .NET `uint.Parse` uses NumberStyles.Integer (AllowLeadingSign):
    // "-0"/"-00" parse to 0 — only a NONZERO negative overflows.
    parse_unsigned_integer(s).ok_or_else(|| format!("uint.Parse(`{s}`)"))
}

/// A pixel-colour field (`FIND PIXEL`, `IF PIXEL COLOR EQUALS`,
/// `IF PIXEL FOUND`): the file stores decimal (`16711680`), but
/// every surface the user sees names the colour in hex — the
/// command list shows `FF0000` and the RGB dialog field is hex
/// (`Convert.ToUInt32(text, 16)`, optional `0x` prefix) — so a
/// hand editor copying what they saw wrote `FF0000` and the
/// whole macro failed to load. Unambiguous hex therefore loads
/// as that colour: a `0x`/`0X` prefix, or a field carrying a
/// hex letter digit. An all-digit field stays decimal, exactly
/// as every existing file means it (`123456` is decimal, not
/// `0x123456`). Past `0xRRGGBB` stays a parse error, like the
/// dialog: an ARGB `FFFFFFFF` could never equal a screen pixel,
/// so accepting it would store a dead colour behind a
/// valid-looking spelling. `#`/signs are not dialog spellings
/// and stay errors; padding is the numeric fields' IsWhite set.
pub(crate) fn parse_color(s: &str) -> Result<u32, String> {
    if let Ok(v) = parse_uint(s) {
        return Ok(v);
    }
    let t = s.trim_matches(is_dotnet_white);
    let (digits, prefixed) = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(rest) => (rest, true),
        None => (t, false),
    };
    let unambiguous_hex = prefixed
        || digits
            .bytes()
            .any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    if unambiguous_hex && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(v) = u32::from_str_radix(digits, 16) {
            if v <= 0xFF_FFFF {
                return Ok(v);
            }
        }
    }
    Err(format!("uint.Parse(`{s}`)"))
}

/// The sole colour field of a copied `describe()` detail column
/// (`FIND PIXEL : FF0000`): the list shows exactly six zero-padded
/// hex digits and nothing else, while the file line carries the
/// colour plus flag/rect fields the canonical parse reads
/// unguarded — so the copied form aborted the whole load. A sole
/// field of exactly six hex digits is that displayed spelling
/// (all-digit included: `123456` displayed is `0x123456`, and no
/// valid canonical line is a sole colour field, so no decimal
/// reading is intercepted). The other spellings [`parse_color`]
/// takes in canonical position — a `0x`/`0X` prefix, or a hex
/// letter digit at any width (`FF`, `00FF0000`) — load here too
/// at the same colour: they are unambiguous, and dropping the
/// flag tail off a line that loaded must not abort the macro.
/// Anything else — a short decimal (`255`, a truncated
/// canonical line), a longer all-digit field (a truncated
/// decimal colour, ambiguous with hex), garbage — is not a
/// colour-only form and keeps its parse error. Colours past
/// `0xRRGGBB` stay errors, matching [`parse_color`]'s hex cap.
pub(crate) fn parse_describe_hex_color(s: &str) -> Option<u32> {
    let t = s.trim_matches(is_dotnet_white);
    if t.len() == 6 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return u32::from_str_radix(t, 16).ok();
    }
    let (digits, prefixed) = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(rest) => (rest, true),
        None => (t, false),
    };
    let unambiguous_hex = prefixed
        || digits
            .bytes()
            .any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    if unambiguous_hex && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(v) = u32::from_str_radix(digits, 16) {
            if v <= 0xFF_FFFF {
                return Some(v);
            }
        }
    }
    None
}

/// Normalised form for comparing a hand-authored enum-name
/// spelling: padding trimmed, ASCII case folded, and internal
/// spaces dropped, so the dialog label (`Log Off`,
/// `Greater Than`) and the enum name (`LogOff`, `GreaterThan`)
/// the command list shows are the same spelling.
pub(crate) fn enum_name_key(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| *c != ' ')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// `SHUTDOWN` type field: the file stores the discriminant
/// (1 ShutDown, 2 Reboot, 3 LogOff, 4 Lock), but the dialog
/// combo and the command list name it (`Shutdown`, `Reboot`,
/// `Log Off`, `Lock`), so a hand-authored line using the
/// displayed name aborted the whole load on `int.Parse`.
/// Accept the names like the mouse/keyboard event parsers do;
/// numeric values (out-of-range included, inert at playback)
/// and unknown-name errors are unchanged.
pub(crate) fn parse_shutdown_type(s: &str) -> Result<i32, String> {
    if let Ok(v) = parse_int(s) {
        return Ok(v);
    }
    match enum_name_key(s).as_str() {
        "shutdown" => Ok(1),
        "reboot" => Ok(2),
        "logoff" => Ok(3),
        "lock" => Ok(4),
        _ => Err(format!("int.Parse(`{s}`)")),
    }
}

/// `MOVE WINDOW` state field as a FILE code (0 Normal,
/// 1 Maximized, 2 Minimized — see `MoveWindowCommand`): the
/// dialog radios read Maximize/Minimize/Normal, so those
/// spellings (and the `-ized` forms) load instead of aborting
/// the whole file. Numeric codes are unchanged; the caller
/// still runs the code through `set_state_code`'s swap.
pub(crate) fn parse_move_window_state(s: &str) -> Result<i32, String> {
    if let Ok(v) = parse_int(s) {
        return Ok(v);
    }
    match enum_name_key(s).as_str() {
        "normal" => Ok(0),
        "maximize" | "maximized" => Ok(1),
        "minimize" | "minimized" => Ok(2),
        _ => Err(format!("int.Parse(`{s}`)")),
    }
}

/// A `0`/`1` flag field's value, tolerating padding around the
/// digit — the same hand-authored-line tolerance the numeric
/// fields (`int.Parse` grammar) and the word fields (mouse /
/// keyboard events, WAIT appear/disappear) already apply, so
/// `:  1` or a trailing space at end of line does not silently
/// load as false and re-save as `0`. Only padding is tolerated:
/// `01`/`true` stay non-flags, as before.
pub(crate) fn flag_value(f: &str) -> Option<bool> {
    match f.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// The colon-merged flag spelling (`: 1`): a middle text field
/// ending in `" :"` merges its colon into the flag field when
/// the canonical tail is written. Padding around the colon and
/// the digit gets the same tolerance as [`flag_value`].
pub(crate) fn colon_flag_value(f: &str) -> Option<bool> {
    f.trim().strip_prefix(':').and_then(flag_value)
}

/// `array[n] == "1"` flag read — missing or non-"1" is false, matching the
/// `try { x = array[n] == "1" } catch { }` pattern used for optional
/// flags, with [`flag_value`]'s padding tolerance.
pub(crate) fn flag_field(fields: &[&str], i: usize) -> bool {
    fields.get(i).and_then(|s| flag_value(s)).unwrap_or(false)
}

/// The fields of a copied displayed row without its trailing
/// blank detail columns: the command list always shows the name
/// plus three detail columns, padding a short `describe()` with
/// blanks, so a command showing one detail column copies with
/// two trailing blank fields and one showing two detail columns
/// with one. Exactly `blanks` trailing blank fields are dropped
/// (never more, so shown text ending in the separator or in
/// blank segments of its own survives), and only from a row of
/// at least the four displayed columns; anything else is
/// returned unchanged for the caller's existing reading.
pub(crate) fn without_trailing_blank_columns<'a>(
    fields: &'a [&'a str],
    blanks: usize,
) -> &'a [&'a str] {
    if fields.len() >= 4
        && fields[fields.len() - blanks..]
            .iter()
            .all(|f| f.trim().is_empty())
    {
        &fields[..fields.len() - blanks]
    } else {
        fields
    }
}

/// The text of a single escaped-text-field command (`TYPE TEXT`,
/// `MESSAGE BOX`, `IF MESSAGE`): the tail re-joined and
/// unescaped, minus the copied row's two trailing blank detail
/// columns (see [`without_trailing_blank_columns`]), which the
/// re-join otherwise absorbed into the text. The canonical
/// writer escapes the separator, so a raw trailing blank-column
/// shape is never its output for the shown text — unless the
/// whole tail already is the writer's exact encoding of the
/// text it unescapes to (an overlapping-separator encoding can
/// end in literal blank segments), in which case the canonical
/// reading stands.
pub(crate) fn escaped_text_field(fields: &[&str]) -> Result<String, String> {
    field(fields, 1)?;
    let stripped = without_trailing_blank_columns(fields, 2);
    if stripped.len() < fields.len() {
        let tail = fields[1..].join(" : ");
        if escape_text_last_field(&crate::unescape_text(&tail)) != tail {
            return Ok(crate::unescape_text(&stripped[1..].join(" : ")));
        }
    }
    Ok(crate::unescape_text(&fields[1..].join(" : ")))
}

/// Caption/name field 1 + regex flag field 2 (CLOSE/SWITCH/MOVE
/// WINDOW, IF WINDOW EXISTS/IN FOCUS, IF PROCESS EXISTS). A
/// caption ending in `" :"` with the regex flag on has no
/// sacrificial form — the writer emits the canonical tail, which
/// merges the trailing colon into the flag field (`... : Notepad
/// : : 1` splits to caption `Notepad`, flag `: 1`). Return the
/// colon to the caption and read the flag after it, like the
/// IF/SET CLIPBOARD colon-flag anchoring; otherwise the caption
/// loses its colon and regex silently flips off on reload.
/// `flag_required` keeps MOVE WINDOW's unguarded `array[2]` read
/// a parse error; the other commands treat a missing flag as
/// regex-off.
pub(crate) fn caption_and_regex_flag(
    fields: &[&str],
    flag_required: bool,
) -> Result<(String, bool), String> {
    // A copied displayed row carries its two trailing blank
    // detail columns after the caption (the regex flag is not
    // shown); drop exactly those before the readings below,
    // which otherwise re-joined them into the caption. Only
    // when no flag-like field remains after the caption: a
    // canonical line's flag (or a flag-like caption segment)
    // keeps its existing positional/anchored reading, blank
    // columns after a real flag included.
    let stripped = without_trailing_blank_columns(fields, 2);
    if stripped.len() < fields.len()
        && stripped[2..]
            .iter()
            .all(|f| flag_value(f).is_none() && colon_flag_value(f).is_none())
    {
        field(stripped, 1)?;
        return Ok((mcr::unescape_title(&stripped[1..].join(" : ")), false));
    }
    // The command list shows these commands as the caption/name
    // alone — the regex flag is not a displayed column. When
    // the caption itself contains `" : "`, copying the
    // displayed columns into a `.mcr` splits into extra fields
    // and the positional flag read a caption segment as the
    // flag, truncating the caption at `fields[1]` (a segment
    // that is not `0`/`1` loads regex-off, so the command
    // silently targeted the truncated name). With no flag-like
    // field anywhere after the caption there is no canonical
    // tail to anchor, so re-join the whole tail as the caption
    // with the unshown flag at its regex-off default, like the
    // WAIT FOR PROCESS/WINDOW describe copies. A flag-like or
    // colon-merged flag field anywhere keeps the existing
    // positional/anchored reading (canonical lines, extra
    // trailing fields after a real flag, and the anchored
    // overlapping-separator form are untouched), as does a
    // flag-like caption segment. At the canonical three-field
    // length a flag-attempt spelling in the flag slot
    // (`true`, `01`, …) also keeps its reading: there it is
    // indistinguishable from a caption segment, and a
    // hand-authored line may carry it as the flag.
    if fields.len() >= 3
        && fields[2..]
            .iter()
            .all(|f| flag_value(f).is_none() && colon_flag_value(f).is_none())
        && (fields.len() > 3 || !flag_attempt_spelling(fields[2]))
    {
        field(fields, 1)?;
        return Ok((mcr::unescape_title(&fields[1..].join(" : ")), false));
    }
    let (caption, regex, _) = caption_and_tail_start(fields, 1, flag_required)?;
    Ok((caption, regex))
}

/// A spelling a hand-authored line may carry in a `0`/`1` flag
/// slot instead of the canonical digit: a boolean word or an
/// integer other than `0`/`1` (`01`, `2`, `-1`), optionally
/// behind the colon a trailing-`" :"` caption merges into the
/// flag field. Empty counts too — it is the truncated-flag
/// shape, not a caption segment worth rescuing at the
/// canonical length.
fn flag_attempt_spelling(f: &str) -> bool {
    let f = f.trim();
    let f = f.strip_prefix(':').map_or(f, str::trim);
    f.is_empty()
        || matches!(
            f.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off"
        )
        || {
            let digits = f.strip_prefix(['+', '-']).unwrap_or(f);
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        }
}

/// [`caption_and_regex_flag`] for a command whose tail after the
/// caption is `tail_len` fields (1 for the flag-only commands, 6
/// for MOVE WINDOW's flag/state/rect), also returning where that
/// tail starts.
///
/// A caption containing the overlapping separator `" : : "`
/// (`a : : b`) survives the writer's escape with a raw `" : "`
/// still inside it (`a :: : b` — the escape replaces only the
/// first, non-overlapping separator), so the written line splits
/// into extra fields and the positional flag field holds a
/// caption segment instead of `0`/`1`. Past the canonical length,
/// when that positional field is not flag-like and the LAST
/// `tail_len` fields form a canonical tail (flag-like head, the
/// rest integers), anchor the tail there and re-join the caption
/// between — like the SET/IF CLIPBOARD anchoring — instead of
/// truncating the caption at `fields[1]` and flipping regex off
/// (MOVE WINDOW's state/rect shifted with it). Extra trailing
/// fields after a positional canonical tail stay ignored, and a
/// caption segment that itself looks like the flag resolves
/// positionally, as before.
pub(crate) fn caption_and_tail_start(
    fields: &[&str],
    tail_len: usize,
    flag_required: bool,
) -> Result<(String, bool, usize), String> {
    let flag_like = |f: &str| flag_value(f).is_some();
    let colon_flag = colon_flag_value;
    if fields.len() > 2 + tail_len {
        let start = fields.len() - tail_len;
        let positional = fields[2];
        let anchored_flag = if let Some(flag) = flag_value(fields[start]) {
            Some((flag, false))
        } else {
            colon_flag(fields[start]).map(|flag| (flag, true))
        };
        // MOVE WINDOW's tail (the only `tail_len` past 1) opens
        // with the state field, which may carry its dialog name
        // (`Maximize`) instead of the file code; the rect fields
        // after it stay integers.
        let tail_like = fields[start + 1..].iter().enumerate().all(|(i, f)| {
            parse_int(f).is_ok() || (tail_len == 6 && i == 0 && parse_move_window_state(f).is_ok())
        });
        if !flag_like(positional)
            && colon_flag(positional).is_none()
            && anchored_flag.is_some()
            && tail_like
        {
            let (regex, colon) = anchored_flag.unwrap();
            let mut written = fields[1..start].join(" : ");
            if colon {
                written.push_str(" :");
            }
            return Ok((mcr::unescape_title(&written), regex, start));
        }
    }
    let caption = mcr::unescape_title(field(fields, 1)?);
    match fields.get(2).copied() {
        Some(f) if colon_flag_value(f).is_some() => {
            Ok((format!("{caption} :"), colon_flag_value(f).unwrap(), 2))
        }
        Some(f) => Ok((caption, flag_value(f).unwrap_or(false), 2)),
        None if flag_required => Err(field(fields, 2).unwrap_err()),
        None => Ok((caption, false, 2)),
    }
}

/// `new Rect(left, top, right, bottom)` from the `L ; T ; W ; H` parts —
/// C# computes `right = left + width`, `bottom = top + height` in
/// unchecked int arithmetic, so `wrapping_add` matches (no panic on
/// `l + w` overflow).
pub(crate) fn rect_wh(parts: &[&str]) -> Result<Rect, String> {
    let l = parse_int(field(parts, 0)?)?;
    let t = parse_int(field(parts, 1)?)?;
    let w = parse_int(field(parts, 2)?)?;
    let h = parse_int(field(parts, 3)?)?;
    Ok(Rect::new(l, t, l.wrapping_add(w), t.wrapping_add(h)))
}

/// Canonical `MOVE WINDOW` line: caption, regex flag, state and
/// the `L : T : W : H` rect. C# reads `array[2]` unguarded in
/// the object initializer — a 2-field line throws and aborts.
/// The 6-field tail (flag/state/rect) anchors to the last
/// fields when an overlapping-separator caption split into
/// extra fields (see `caption_and_tail_start`).
fn parse_move_window_canonical(fields: &[&str]) -> Result<SharedCommand, String> {
    let (window_caption, treat_as_regex, tail) = caption_and_tail_start(fields, 6, true)?;
    let mut c = MoveWindowCommand {
        window_caption,
        treat_as_regex,
        state: 0,
        rect: Rect::EMPTY,
    };
    c.set_state_code(parse_move_window_state(field(fields, tail + 1)?)?);
    let l = parse_int(field(fields, tail + 2)?)?;
    let t = parse_int(field(fields, tail + 3)?)?;
    let w = parse_int(field(fields, tail + 4)?)?;
    let h = parse_int(field(fields, tail + 5)?)?;
    c.rect = Rect::new(l, t, l.wrapping_add(w), t.wrapping_add(h));
    Ok(mcr::shared_command(c))
}

impl CommandParser for MiscCommandParser {
    fn bare_keywords(&self) -> &'static [&'static str] {
        // Blank-detail displayed rows copied bare (see
        // `bare_name_describe_copy_of_blank_detail_commands_loads`
        // in command_parsers).
        &[
            "MESSAGE BOX",
            "OPEN WEBSITE",
            "OPEN URL",
            "DELETE FILE",
            "RASCONNECT",
            "DIAL-UP/VPN",
            "CLOSE WINDOW",
            "SWITCH TO WINDOW",
            // Both displayed text columns blank (see
            // `blank_second_column_and_unnamed_vk_describe_copies_load`
            // in command_parsers).
            "OPEN FILE",
            "COPY FILE",
        ]
    }

    fn field_keywords(&self) -> &'static [&'static str] {
        &[
            "MESSAGE BOX",
            "OPEN WEBSITE",
            // Displayed name of `OPEN WEBSITE` in the command list.
            "OPEN URL",
            "OPEN FILE",
            "DELETE FILE",
            "COPY FILE",
            "SHUTDOWN",
            "RASCONNECT",
            // Displayed name of `RASCONNECT` in the command list.
            "DIAL-UP/VPN",
            "CLOSE WINDOW",
            "SWITCH TO WINDOW",
            "MOVE WINDOW",
            "FIND PIXEL",
            "FIND IMAGE",
            "RUN CSHARP",
        ]
    }

    fn build(&self, matched: MatchedLine<'_>) -> Result<SharedCommand, String> {
        if let MatchedLine::Bare { keyword } = matched {
            return Ok(match keyword {
                "MESSAGE BOX" => mcr::shared_command(MessageBoxCommand {
                    message_text: String::new(),
                }),
                "OPEN WEBSITE" | "OPEN URL" => {
                    mcr::shared_command(UrlCommand { url: String::new() })
                }
                "DELETE FILE" => mcr::shared_command(DeleteFileCommand {
                    filename: String::new(),
                }),
                "RASCONNECT" | "DIAL-UP/VPN" => mcr::shared_command(RasCommand {
                    connection_name: String::new(),
                }),
                "CLOSE WINDOW" => mcr::shared_command(CloseWindowCommand {
                    window_caption: String::new(),
                    treat_as_regex: false,
                }),
                "SWITCH TO WINDOW" => mcr::shared_command(SwitchToWindowCommand {
                    window_caption: String::new(),
                    treat_as_regex: false,
                }),
                "OPEN FILE" => mcr::shared_command(FileOpenCommand {
                    filename: String::new(),
                    arguments: String::new(),
                    run_as_administrator: false,
                }),
                "COPY FILE" => mcr::shared_command(CopyFileCommand {
                    from_filename: String::new(),
                    to_filename: String::new(),
                }),
                _ => return Err(format!("no parser for bare `{keyword}`")),
            });
        }
        let MatchedLine::Fields { keyword, fields } = matched else {
            return Err("unexpected match shape".to_string());
        };
        Ok(match keyword {
            // Single escaped text field (see
            // `escaped_text_field`): re-join the tail so
            // authored text containing the raw `" : "`
            // separator is shown in full instead of truncating
            // at `fields[1]`, minus a copied row's trailing
            // blank detail columns.
            "MESSAGE BOX" => mcr::shared_command(MessageBoxCommand {
                message_text: escaped_text_field(&fields)?,
            }),
            // Single raw text field: re-join the tail (like
            // MESSAGE BOX above) so a value containing the raw
            // `" : "` separator is not truncated at `fields[1]`
            // on reload.
            "OPEN WEBSITE" | "OPEN URL" => {
                field(&fields, 1)?;
                mcr::shared_command(UrlCommand {
                    url: fields[1..].join(" : "),
                })
            }
            "OPEN FILE" => {
                // `OPEN FILE : <filename> : <arguments> : <adminFlag>`
                // — the arguments are a raw middle field followed
                // only by the `0`/`1` flag, like SET CLIPBOARD's
                // text before its prompt flag. A raw `" : "` inside
                // the arguments (hand-edited/pasted macro) shifts
                // the flag, truncating the arguments and flipping
                // run-as-administrator off; arguments ending in
                // `" :"` merge their colon into the flag field
                // (`... : args : : 1` splits to `args`, `: 1`).
                // Past the canonical length, when the LAST field
                // is flag-like (or a colon-merged flag), anchor
                // the flag there and re-join the arguments
                // between, returning a merged colon to the
                // arguments — even when an arguments segment in
                // the positional flag slot itself looks like the
                // flag (`--count : 1 : --verbose : 0` is the
                // writer's own line for those arguments with the
                // flag off, and reading the segment as the flag
                // truncated the arguments and flipped
                // run-as-administrator on). Extra trailing fields
                // after a positional flag still parse as before
                // when none of them anchors a flag at the end
                // (`args : 1 : extra`, `a : 1 : b`).
                //
                // The command list shows only the filename and
                // arguments — the flag is not a displayed column
                // — and the dialog accepts `" : "` in the
                // arguments (the canonical line anchors it, as
                // above) while refusing it in the filename.
                // Copying those displayed columns into a `.mcr`
                // therefore splits separator-bearing arguments
                // into extra fields with no flag at all, and
                // the positional flag read an arguments segment
                // as the flag, truncating the arguments. With
                // no flag-like or colon-merged flag field after
                // the filename there is no canonical tail to
                // anchor, so re-join the whole tail as the
                // arguments with the unshown flag off, like
                // the caption describe copies. At the canonical
                // four-field length a flag-attempt spelling in
                // the flag slot (`yes`, `2`, `00`, …) keeps its
                // reading: there it is indistinguishable from
                // an arguments segment, and hand-authored lines
                // carry it as the flag.
                // The displayed row shows filename and
                // arguments, so a copy carries one trailing
                // blank detail column where the canonical line
                // carries the flag; drop exactly that blank
                // (a blank flag slot reads admin-off either
                // way, and a blank after a real flag is an
                // ignored extra field), instead of re-joining
                // it into the arguments below.
                let fields = without_trailing_blank_columns(&fields, 1);
                let flag_like = |f: &str| flag_value(f).is_some();
                let colon_flag = colon_flag_value;
                let last = fields[fields.len() - 1];
                let (arguments, run_as_administrator) = if fields.len() >= 4
                    && fields[3..]
                        .iter()
                        .all(|f| !flag_like(f) && colon_flag(f).is_none())
                    && (fields.len() > 4 || !flag_attempt_spelling(fields[3]))
                {
                    (fields[2..].join(" : "), false)
                } else if fields.len() == 4 && colon_flag(last).is_some() {
                    (format!("{} :", fields[2]), colon_flag(last).unwrap())
                } else if fields.len() > 4 && (flag_like(last) || colon_flag(last).is_some()) {
                    let mut arguments = fields[2..fields.len() - 1].join(" : ");
                    if colon_flag(last).is_some() {
                        arguments.push_str(" :");
                    }
                    (
                        arguments,
                        colon_flag(last)
                            .or_else(|| flag_value(last))
                            .unwrap_or(false),
                    )
                } else {
                    (
                        fields.get(2).copied().unwrap_or("").to_string(),
                        flag_field(&fields, 3),
                    )
                };
                mcr::shared_command(FileOpenCommand {
                    filename: field(fields, 1)?.to_string(),
                    arguments,
                    run_as_administrator,
                })
            }
            // Single raw text field: re-join the tail like OPEN
            // WEBSITE, so a path containing `" : "` deletes that
            // file instead of its truncated namesake.
            "DELETE FILE" => {
                field(&fields, 1)?;
                mcr::shared_command(DeleteFileCommand {
                    filename: fields[1..].join(" : "),
                })
            }
            // The destination is the raw last field: re-join its
            // tail so a destination path containing `" : "` is
            // written in full instead of truncating at
            // `fields[2]`. A missing destination is the blank
            // second displayed column copied without its
            // invisible trailing separator (`COPY FILE :
            // from.txt`), loading empty like OPEN FILE's
            // missing arguments; a missing source (`COPY FILE :`
            // with its payload absent) stays a parse error.
            "COPY FILE" => mcr::shared_command(CopyFileCommand {
                from_filename: field(&fields, 1)?.to_string(),
                to_filename: if fields.len() > 2 {
                    fields[2..].join(" : ")
                } else {
                    String::new()
                },
            }),
            "SHUTDOWN" => mcr::shared_command(ShutdownCommand {
                shut_type: parse_shutdown_type(field(&fields, 1)?)?,
            }),
            // Single raw text field: re-join the tail like OPEN
            // WEBSITE.
            "RASCONNECT" | "DIAL-UP/VPN" => {
                field(&fields, 1)?;
                mcr::shared_command(RasCommand {
                    connection_name: fields[1..].join(" : "),
                })
            }
            "CLOSE WINDOW" => {
                let (window_caption, treat_as_regex) = caption_and_regex_flag(&fields, false)?;
                mcr::shared_command(CloseWindowCommand {
                    window_caption,
                    treat_as_regex,
                })
            }
            "SWITCH TO WINDOW" => {
                let (window_caption, treat_as_regex) = caption_and_regex_flag(&fields, false)?;
                mcr::shared_command(SwitchToWindowCommand {
                    window_caption,
                    treat_as_regex,
                })
            }
            "MOVE WINDOW" => {
                // The displayed detail columns are the caption
                // plus the rect alone (`MOVE WINDOW | Notepad |
                // 10 : 20 : 800 : 600` — no regex flag, no
                // state); copied into a `.mcr` that shape
                // shifted into the flag/state slots and aborted
                // on the missing rect tail. A caption itself
                // containing `" : "` (`Settings : General`)
                // splits the copy into extra fields and aborted
                // the same way (or on the caption segment read
                // as the state). So a line whose last four
                // fields are integers is the displayed rect
                // behind a re-joined caption, with the unshown
                // flag/state at their defaults — but only as a
                // rescue when the canonical parse itself fails,
                // so no loadable canonical reading (a garbage
                // flag field, an anchored overlapping-separator
                // caption) is re-read as a describe copy. Past
                // six fields the caption's second segment must
                // also not be flag-like: a truncated canonical
                // line (flag/state present, rect short its
                // height) keeps its parse error instead of
                // becoming a separator-bearing caption. A
                // non-integer tail likewise keeps the canonical
                // parse and its error. Trailing blank fields are
                // the copied row's blank detail columns past the
                // displayed rect, so the rect is read before
                // them; a blank rect field itself is not
                // trimmed away.
                let mut n = fields.len();
                while n > 6 && fields[n - 1].trim().is_empty() {
                    n -= 1;
                }
                let describe_rect = if n >= 6 {
                    match (
                        parse_int(fields[n - 4]),
                        parse_int(fields[n - 3]),
                        parse_int(fields[n - 2]),
                        parse_int(fields[n - 1]),
                    ) {
                        (Ok(l), Ok(t), Ok(w), Ok(h)) => Some((l, t, w, h)),
                        _ => None,
                    }
                } else {
                    None
                }
                .filter(|_| {
                    n == 6
                        || (flag_value(fields[2]).is_none()
                            && colon_flag_value(fields[2]).is_none())
                });
                match describe_rect {
                    Some((l, t, w, h)) => match parse_move_window_canonical(&fields) {
                        Ok(canonical) => canonical,
                        Err(_) => mcr::shared_command(MoveWindowCommand {
                            window_caption: mcr::unescape_title(&fields[1..n - 4].join(" : ")),
                            treat_as_regex: false,
                            state: 0,
                            rect: Rect::new(l, t, l.wrapping_add(w), t.wrapping_add(h)),
                        }),
                    },
                    None => parse_move_window_canonical(&fields)?,
                }
            }
            "FIND PIXEL" if fields.len() == 2 && parse_describe_hex_color(fields[1]).is_some() => {
                // Copied displayed columns: the colour alone in
                // hex (see `parse_describe_hex_color`), with the
                // unshown flags/rect at their defaults.
                mcr::shared_command(FindPixelCommand {
                    color: parse_describe_hex_color(fields[1]).unwrap(),
                    foreground_window_only: false,
                    search_in_rect: false,
                    rectangle_to_search_in: Rect::EMPTY,
                })
            }
            "FIND PIXEL" => {
                // File field order `T : L : B : R` -> Rect(left, top,
                // right, bottom); the rect is only read when fields[4..7]
                // exist (`array.Length > 4` guard).
                let rect = if fields.len() > 4 {
                    Rect::new(
                        parse_int(field(&fields, 5)?)?,
                        parse_int(field(&fields, 4)?)?,
                        parse_int(field(&fields, 7)?)?,
                        parse_int(field(&fields, 6)?)?,
                    )
                } else {
                    Rect::EMPTY
                };
                mcr::shared_command(FindPixelCommand {
                    color: parse_color(field(&fields, 1)?)?,
                    // `ForegroundWindowOnly = array[2] == "1"` is
                    // unguarded — a missing field is a parse error.
                    foreground_window_only: flag_value(field(&fields, 2)?).unwrap_or(false),
                    search_in_rect: flag_field(&fields, 3),
                    rectangle_to_search_in: rect,
                })
            }
            "FIND IMAGE" => {
                // The command list shows no detail columns for
                // this command — the name alone — so copying the
                // displayed row into a `.mcr` yields the bare
                // keyword, with or without its trailing blank
                // detail columns, which aborted the whole load
                // on the missing payload. Load it with the
                // unshown payload at its empty default, like the
                // canonical empty-payload line; a present but
                // malformed payload keeps its parse error.
                if fields.len() == 1 || fields[1..].iter().all(|f| f.trim().is_empty()) {
                    return Ok(mcr::shared_command(FindImageCommand::default()));
                }
                let mut c = FindImageCommand::try_from_base64(field(&fields, 1)?)?;
                // Unguarded `array[2] == "1"` like FIND PIXEL.
                c.foreground_window_only = flag_value(field(&fields, 2)?).unwrap_or(false);
                if fields.len() > 3 {
                    c.similarity = parse_int(field(&fields, 3)?)?;
                }
                if fields.len() > 4 && !fields[4].is_empty() {
                    // `L;T;W;H` semicolon-separated.
                    let parts: Vec<&str> = fields[4].split(';').collect();
                    c.search_region = Some(rect_wh(&parts)?);
                }
                mcr::shared_command(c)
            }
            // Only {#crlf#} is unescaped — " :: " survives literally.
            // The code is the only field, so re-join the tail: a
            // spaced ternary colon ("ok ? 1 : 2") in authored code
            // was silently cut at the first separator on load.
            "RUN CSHARP" => {
                // Bare-name displayed row copied into a `.mcr`,
                // with or without its trailing blank detail
                // columns, like FIND IMAGE above: load with
                // empty code (not the dialog's template
                // default, which would run on playback) instead
                // of aborting the whole load or absorbing the
                // blank columns into the code.
                if fields.len() == 1 || fields[1..].iter().all(|f| f.trim().is_empty()) {
                    return Ok(mcr::shared_command(RunCSharpCommand {
                        csharp_code: String::new(),
                    }));
                }
                field(&fields, 1)?;
                mcr::shared_command(RunCSharpCommand {
                    csharp_code: mcr::unescape_csharp(&fields[1..].join(" : ")),
                })
            }
            _ => return Err(format!("no parser for `{keyword}`")),
        })
    }
}

/// Register this module's parser with the global `mcr` registry — called
/// once from the engine assembly (`commands::register_parsers` or lib.rs).
pub fn register_misc_parser() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| mcr::register_command_parser(Box::new(MiscCommandParser)));
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::RepeatState;
    use crate::host::{PlatformHost, PlaybackHost, ScreenCapture, ScreenCaptureRgb24};
    use crate::screen_match::decode_to_rgb24;
    use crate::settings::Settings;
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// Test host — `PlatformHost` methods take `&self`, so the recorded
    /// state lives behind `Mutex`/atomics.
    struct MockHost {
        screen_w: i32,
        screen_h: i32,
        pixels: Vec<u8>, // rgb24 buffer for capture_screen_rgb24
        cursor: Mutex<Option<(i32, i32)>>,
        pub set_cursor_calls: Mutex<Vec<(i32, i32)>>,
        pub shutdown_codes: Mutex<Vec<i32>>,
        pub locked: AtomicBool,
        pub opened_urls: Mutex<Vec<String>>,
        pub opened_files: Mutex<Vec<(String, String, bool)>>,
        pub vpn: Mutex<Vec<String>>,
        pub window_ops: Mutex<Vec<String>>,
        pub backend_warnings: Mutex<Vec<(String, String)>>,
        pub capture_calls: std::sync::atomic::AtomicUsize,
        /// When set, `set_cursor_pos` flips this flag — simulates the
        /// user pressing stop while the cursor-park move lands.
        pub stop_on_set_cursor: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, the checked URL launch fails; `stop_on_url`
        /// additionally flips that flag first — simulates stop
        /// landing while the launcher wait was in flight and the
        /// launcher then exiting nonzero.
        pub fail_url: AtomicBool,
        pub stop_on_url: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, `queue_backend_warning` flips this flag —
        /// simulates stop landing while the unsupported-regex
        /// warning is being queued, before the window op runs.
        pub stop_on_warning: Mutex<Option<Arc<AtomicBool>>>,
    }

    impl MockHost {
        /// Crop `rect` out of the full-screen `pixels` buffer; returns the
        /// capture plus the buffer's true origin — the crop clamps
        /// negative edges to 0, so `(0,0)` of the buffer is
        /// `(rect.left.max(0), rect.top.max(0))`, not necessarily the
        /// requested top-left (bead open-recorder-rs-74h).
        fn crop(&self, rect: Rect) -> Option<ScreenCapture> {
            let w = rect.width().max(0);
            let h = rect.height().max(0);
            if w <= 0 || h <= 0 {
                return None;
            }
            let sw = self.screen_w.max(0) as usize;
            let ox = rect.left.max(0);
            let oy = rect.top.max(0);
            let mut rgb24 = Vec::with_capacity((w * h * 3) as usize);
            for y in oy..oy + h {
                for x in ox..ox + w {
                    let i = (y as usize * sw + x as usize) * 3;
                    if i + 2 >= self.pixels.len() {
                        return None;
                    }
                    rgb24.extend_from_slice(&self.pixels[i..i + 3]);
                }
            }
            Some(ScreenCapture {
                origin_x: ox,
                origin_y: oy,
                image: ScreenCaptureRgb24 {
                    width: w,
                    height: h,
                    rgb24,
                },
            })
        }
    }

    impl PlatformHost for MockHost {
        fn set_cursor_pos(&self, x: i32, y: i32) {
            if let Some(flag) = self.stop_on_set_cursor.lock().unwrap().as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            *self.cursor.lock().unwrap() = Some((x, y));
            self.set_cursor_calls.lock().unwrap().push((x, y));
        }
        fn get_cursor_pos(&self) -> Option<(i32, i32)> {
            *self.cursor.lock().unwrap()
        }
        fn screen_width(&self) -> i32 {
            self.screen_w
        }
        fn screen_height(&self) -> i32 {
            self.screen_h
        }
        fn capture_screen_rgb24(&self, rect: Rect) -> Option<ScreenCaptureRgb24> {
            self.crop(rect).map(|cap| cap.image)
        }
        fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
            self.capture_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.crop(rect)
        }

        fn open_url(&self, url: &str) {
            self.opened_urls.lock().unwrap().push(url.to_string());
        }
        fn open_url_checked_stoppable(
            &self,
            url: &str,
            _is_stopped: &dyn Fn() -> bool,
        ) -> Result<(), String> {
            if let Some(flag) = self.stop_on_url.lock().unwrap().as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            if self.fail_url.load(Ordering::SeqCst) {
                return Err("launcher exited with exit status: 1".to_string());
            }
            self.open_url(url);
            Ok(())
        }
        fn open_file(&self, path: &str, args: &str, admin: bool) {
            self.opened_files
                .lock()
                .unwrap()
                .push((path.to_string(), args.to_string(), admin));
        }
        fn shutdown_system(&self, code: i32) {
            self.shutdown_codes.lock().unwrap().push(code);
        }
        fn lock_workstation(&self) {
            self.locked.store(true, Ordering::SeqCst);
        }
        fn connect_vpn(&self, name: &str) {
            self.vpn.lock().unwrap().push(name.to_string());
        }
        fn close_window_by_title(&self, title: &str, _regex: bool) {
            self.window_ops
                .lock()
                .unwrap()
                .push(format!("close:{title}"));
        }
        fn switch_to_window_by_title(&self, title: &str, _regex: bool) {
            self.window_ops
                .lock()
                .unwrap()
                .push(format!("switch:{title}"));
        }
        fn set_window_rect_by_title(
            &self,
            title: &str,
            _regex: bool,
            state: i32,
            rect: Option<Rect>,
        ) {
            self.window_ops
                .lock()
                .unwrap()
                .push(format!("move:{title}:state={state}:rect={rect:?}"));
        }
        fn queue_backend_warning(&self, key: &str, msg: String) {
            if let Some(flag) = self.stop_on_warning.lock().unwrap().as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            self.backend_warnings
                .lock()
                .unwrap()
                .push((key.to_string(), msg));
        }
    }

    impl MockHost {
        fn new(w: i32, h: i32) -> Self {
            Self {
                screen_w: w,
                screen_h: h,
                pixels: vec![0; (w * h * 3).max(0) as usize],
                cursor: Mutex::new(None),
                set_cursor_calls: Mutex::new(Vec::new()),
                shutdown_codes: Mutex::new(Vec::new()),
                locked: AtomicBool::new(false),
                opened_urls: Mutex::new(Vec::new()),
                opened_files: Mutex::new(Vec::new()),
                vpn: Mutex::new(Vec::new()),
                window_ops: Mutex::new(Vec::new()),
                backend_warnings: Mutex::new(Vec::new()),
                capture_calls: std::sync::atomic::AtomicUsize::new(0),
                stop_on_set_cursor: Mutex::new(None),
                fail_url: AtomicBool::new(false),
                stop_on_url: Mutex::new(None),
                stop_on_warning: Mutex::new(None),
            }
        }
        /// Fill the capture buffer with a solid `0xRRGGBB` color.
        fn solid(w: i32, h: i32, color: u32) -> Self {
            let mut m = Self::new(w, h);
            for px in m.pixels.as_chunks_mut::<3>().0 {
                px[0] = (color >> 16) as u8;
                px[1] = (color >> 8) as u8;
                px[2] = color as u8;
            }
            m
        }
        fn set_pixel(&mut self, x: i32, y: i32, color: u32) {
            let i = ((y * self.screen_w + x) * 3) as usize;
            self.pixels[i] = (color >> 16) as u8;
            self.pixels[i + 1] = (color >> 8) as u8;
            self.pixels[i + 2] = color as u8;
        }
    }

    struct MockPlayback {
        messages: Mutex<Vec<String>>,
        stopped: Arc<AtomicBool>,
    }
    impl PlaybackHost for MockPlayback {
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
        }
    }

    struct Shared;
    impl MacroCommand for Shared {
        fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "SHARED"
        }
        fn to_line(&self) -> String {
            "SHARED".to_string()
        }
    }

    fn run(cmd: &mut dyn MacroCommand, host: &dyn PlatformHost, playback: &mut dyn PlaybackHost) {
        let commands: Vec<crate::command::SharedCommand> = vec![Arc::new(Mutex::new(Shared))];
        let labels = HashMap::new();
        let mut repeaters: Vec<RepeatState> = Vec::new();
        let settings = Settings::default();
        let (own_kind, own_mouse_event_code) = crate::command::probe(&commands, 0);
        let mut cx = CommandContext {
            index: 0,
            commands: &commands,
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
        let _ = cmd.process(&mut cx);
    }

    fn playback() -> MockPlayback {
        MockPlayback {
            messages: Mutex::new(Vec::new()),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    // ---------- to_line golden strings (fixture-verbatim) ----------

    #[test]
    fn message_box_trailing_colon_survives_save_reload() {
        // The line parser strips one trailing " :" before splitting
        // fields, so a message ending in " :" (or consisting of just
        // ":") used to lose its tail on save/reload — ":" vanished
        // as a command entirely. The overlapping " : : " spelling
        // already round-trips in this re-joined last field and must
        // keep doing so.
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
            // Long multi-line Unicode with an interior separator:
            // the escape chain must carry it whole, not truncate
            // at the first " : " or mangle non-ASCII text.
            "d\u{00f2}ng m\u{1ed9}t : ti\u{1ebf}p\r\nd\u{00f2}ng hai \u{1f600}",
        ] {
            let c = MessageBoxCommand {
                message_text: text.to_string(),
            };
            let line = c.to_line();
            let cmds =
                crate::mcr::parse_commands(&line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "text {text:?} line `{line}`");
            assert_eq!(
                cmds[0].lock().unwrap().describe(),
                vec!["MESSAGE BOX".to_string(), text.to_string()],
                "text {text:?} line `{line}`"
            );
            // Re-saving the reloaded command is a fixed point.
            assert_eq!(cmds[0].lock().unwrap().to_line(), line, "text {text:?}");
        }
        // A line written before the sacrificial suffix existed
        // still has one trailing " :" eaten by the strip. The
        // lone-":" line that spelling produced used to vanish
        // entirely; the hand-authored-separator rescue now loads
        // it as the ":" message it always spelled (recovering
        // macros saved by older writers) and re-saves it in the
        // canonical sacrificial form, a fixed point.
        let cmds = crate::mcr::parse_commands("MESSAGE BOX : abc :").unwrap();
        assert_eq!(
            cmds[0].lock().unwrap().describe(),
            vec!["MESSAGE BOX".to_string(), "abc".to_string()]
        );
        let cmds = crate::mcr::parse_commands("MESSAGE BOX : :").unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].lock().unwrap().describe(),
            vec!["MESSAGE BOX".to_string(), ":".to_string()]
        );
        assert_eq!(cmds[0].lock().unwrap().to_line(), "MESSAGE BOX : : :");
    }

    #[test]
    fn to_line_golden_strings() {
        assert_eq!(
            MessageBoxCommand {
                message_text: "multi\nline".into()
            }
            .to_line(),
            "MESSAGE BOX : multi{#crlf#}line"
        );
        assert_eq!(
            MessageBoxCommand {
                message_text: "a : b".into()
            }
            .to_line(),
            "MESSAGE BOX : a :: b"
        );
        assert_eq!(
            UrlCommand {
                url: "https://example.com".into()
            }
            .to_line(),
            "OPEN WEBSITE : https://example.com"
        );
        assert_eq!(
            FileOpenCommand {
                filename: "C:\\Tools\\app.exe".into(),
                arguments: "--flag value".into(),
                run_as_administrator: true,
            }
            .to_line(),
            "OPEN FILE : C:\\Tools\\app.exe : --flag value : 1"
        );
        assert_eq!(
            DeleteFileCommand {
                filename: "/tmp/junk.tmp".into()
            }
            .to_line(),
            "DELETE FILE : /tmp/junk.tmp"
        );
        assert_eq!(
            CopyFileCommand {
                from_filename: "/a.txt".into(),
                to_filename: "/b.txt".into()
            }
            .to_line(),
            "COPY FILE : /a.txt : /b.txt"
        );
        for code in 1..=4 {
            assert_eq!(
                ShutdownCommand { shut_type: code }.to_line(),
                format!("SHUTDOWN : {code}")
            );
        }
        assert_eq!(
            RasCommand {
                connection_name: "Work Dial-up".into()
            }
            .to_line(),
            "RASCONNECT : Work Dial-up"
        );
        assert_eq!(
            CloseWindowCommand {
                window_caption: "Untitled : Doc".into(),
                treat_as_regex: true,
            }
            .to_line(),
            "CLOSE WINDOW : Untitled :: Doc : 1"
        );
        assert_eq!(
            SwitchToWindowCommand {
                window_caption: "Notepad".into(),
                treat_as_regex: false,
            }
            .to_line(),
            "SWITCH TO WINDOW : Notepad : 0"
        );
        assert_eq!(
            FindPixelCommand {
                color: 65280,
                foreground_window_only: false,
                search_in_rect: true,
                rectangle_to_search_in: Rect::from_edges(100, 200, 300, 400),
            }
            .to_line(),
            "FIND PIXEL : 65280 : 0 : 1 : 100 : 200 : 300 : 400"
        );
    }

    #[test]
    fn move_window_to_line_and_state_swap_roundtrip() {
        // File `... : 2 : ...` stores State=1 (swapped); to_line must write
        // the file code back, not the stored state.
        let mut c = MoveWindowCommand {
            window_caption: "Calculator".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(200, 200, 600, 500),
        };
        c.set_state_code(2);
        assert_eq!(c.state, 1);
        assert_eq!(c.state_code(), 2);
        assert_eq!(
            c.to_line(),
            "MOVE WINDOW : Calculator : 0 : 2 : 200 : 200 : 400 : 300"
        );
        c.set_state_code(1);
        assert_eq!(c.state, 2);
        assert_eq!(c.state_code(), 1);
        assert_eq!(
            c.to_line(),
            "MOVE WINDOW : Calculator : 0 : 1 : 200 : 200 : 400 : 300"
        );
        c.set_state_code(0);
        assert_eq!(c.state, 0);
        // Escaped title round-trips through escape_caption only.
        c.window_caption = "Untitled : - Notepad".into();
        c.treat_as_regex = true;
        assert_eq!(
            c.to_line(),
            "MOVE WINDOW : Untitled :: - Notepad : 1 : 0 : 200 : 200 : 400 : 300"
        );
    }

    #[test]
    fn move_window_describe_reports_left_top_width_height() {
        // The command-list detail must use the same L : T : W : H
        // order as the file line and the edit dialog's X/Y fields;
        // transposing left/top misreports where the window will go
        // whenever x != y (including negative off-primary positions).
        let c = MoveWindowCommand {
            window_caption: "Notepad".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(-1920, 50, -1120, 650),
        };
        assert_eq!(c.describe()[2], "-1920 : 50 : 800 : 600");
    }

    #[test]
    fn move_window_process_passes_swapped_state_and_rect_only_when_normal() {
        let host = MockHost::new(100, 100);
        let mut pb = playback();
        let mut c = MoveWindowCommand {
            window_caption: "W".into(),
            treat_as_regex: true,
            state: 0,
            rect: Rect::new(1, 2, 3, 4),
        };
        run(&mut c, &host, &mut pb);
        assert_eq!(host.window_ops.lock().unwrap().len(), 1);
        assert!(host.window_ops.lock().unwrap()[0].contains("state=0"));
        assert!(host.window_ops.lock().unwrap()[0].contains("rect=Some"));

        // state != 0 -> rect is None (ShowWindow only).
        c.state = 2;
        run(&mut c, &host, &mut pb);
        assert!(host.window_ops.lock().unwrap()[1].contains("state=2"));
        assert!(host.window_ops.lock().unwrap()[1].contains("rect=None"));
    }

    #[test]
    fn move_window_playback_clamps_extreme_rect() {
        // The edit dialog limits position to ±100000 and size to
        // 0..=100000 (non-zero for Normal), but a hand-edited file
        // can carry i32 extremes. Playback clamps the applied rect
        // to the dialog ranges; the stored rect (and therefore the
        // serialized line) stays verbatim.
        let host = MockHost::new(100, 100);
        let mut pb = playback();
        let mut c = MoveWindowCommand {
            window_caption: "W".into(),
            treat_as_regex: false,
            state: 0,
            // L/T past the dialog bound, W/H wrapping through the
            // edge encoding (right = L + W overflows i32).
            rect: Rect::new(100_001, -100_001, i32::MIN, 2_000_000_000),
        };
        run(&mut c, &host, &mut pb);
        let ops = host.window_ops.lock().unwrap();
        assert!(
            ops[0].contains(
                "rect=Some(Rect { left: 100000, top: -100000, right: 200000, bottom: 0 })"
            ),
            "extreme rect must clamp to ±100000 pos / 100000 size: {}",
            ops[0]
        );
        drop(ops);
        assert_eq!(
            c.rect,
            Rect::new(100_001, -100_001, i32::MIN, 2_000_000_000)
        );

        // Boundary values pass through unchanged; degenerate sizes
        // clamp up to 1 so the move leg still applies.
        assert_eq!(
            clamp_move_window_rect(Rect::new(-100_000, 100_000, 0, 200_000)),
            Rect::new(-100_000, 100_000, 0, 200_000)
        );
        assert_eq!(
            clamp_move_window_rect(Rect::new(i32::MIN, i32::MAX, i32::MIN, i32::MAX)),
            Rect::new(-100_000, 100_000, -99_999, 100_001)
        );
        assert_eq!(
            clamp_move_window_rect(Rect::new(10, 20, 5, 20)),
            Rect::new(10, 20, 11, 21)
        );
    }

    #[test]
    fn move_window_extreme_line_parses_verbatim_and_overflow_field_errors() {
        // Pin: the ±100000 clamp is playback-only. A hand-edited line
        // at the i32 extremes (L/T/W/H all wrapping through the edge
        // encoding) parses and serializes back verbatim — clamping
        // the stored rect would silently rewrite the user's file on
        // the next save.
        let line = "MOVE WINDOW : W : 0 : 0 : -2147483648 : 2147483647 : 2147483647 : -2147483648";
        assert_eq!(parse_to_line(line).as_deref(), Some(line));
        // A field past i32 is a parse error (C# int.Parse
        // OverflowException aborts the read), never a wrapped or
        // clamped coordinate.
        let factories: Vec<Box<dyn CommandParser>> = vec![Box::new(MiscCommandParser)];
        assert!(crate::mcr::parse_command_string(
            "MOVE WINDOW : W : 0 : 0 : 2147483648 : 0 : 100 : 100",
            &factories
        )
        .is_err());
        assert!(crate::mcr::parse_command_string(
            "MOVE WINDOW : W : 0 : 0 : 0 : 0 : 99999999999999999999 : 100",
            &factories
        )
        .is_err());
    }

    // ---------- process behaviour ----------

    #[test]
    fn message_box_shows_text() {
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let mut c = MessageBoxCommand {
            message_text: "hi".into(),
        };
        run(&mut c, &host, &mut pb);
        assert_eq!(pb.messages.lock().unwrap().as_slice(), ["hi"]);
    }

    #[test]
    fn message_box_does_not_prompt_after_stop() {
        // Entry stop check: a stop landing after the worker's
        // boundary check must not pop the blocking modal.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::SeqCst);
        let mut c = MessageBoxCommand {
            message_text: "hi".into(),
        };
        run(&mut c, &host, &mut pb);
        assert!(pb.messages.lock().unwrap().is_empty());
    }

    #[test]
    fn url_and_file_and_vpn_dispatch_to_host() {
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let mut u = UrlCommand {
            url: "https://x".into(),
        };
        run(&mut u, &host, &mut pb);
        let mut f = FileOpenCommand {
            filename: "/a".into(),
            arguments: "-v".into(),
            run_as_administrator: true,
        };
        run(&mut f, &host, &mut pb);
        let mut r = RasCommand {
            connection_name: "VPN".into(),
        };
        run(&mut r, &host, &mut pb);
        assert_eq!(*host.opened_urls.lock().unwrap(), ["https://x"]);
        assert_eq!(
            *host.opened_files.lock().unwrap(),
            [("/a".to_string(), "-v".to_string(), true)]
        );
        assert_eq!(*host.vpn.lock().unwrap(), ["VPN"]);
    }

    #[test]
    fn open_url_and_file_do_not_launch_after_stop() {
        // Stop can land between the worker's command-boundary check
        // and this command's entry: launching then opens a browser /
        // app after the user aborted playback.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::SeqCst);
        let mut u = UrlCommand {
            url: "https://x".into(),
        };
        run(&mut u, &host, &mut pb);
        let mut f = FileOpenCommand {
            filename: "/a".into(),
            arguments: String::new(),
            run_as_administrator: false,
        };
        run(&mut f, &host, &mut pb);
        assert!(host.opened_urls.lock().unwrap().is_empty());
        assert!(host.opened_files.lock().unwrap().is_empty());
    }

    #[test]
    fn open_url_launch_failure_after_stop_stays_silent() {
        // Stop landing during the launcher wait, with the
        // launcher then exiting nonzero, must not pop the
        // playback error dialog for an abort the user asked
        // for — the same post-wait silence the clipboard and
        // VPN arms already keep. A launch failure with no stop
        // still surfaces.
        let host = MockHost::new(10, 10);
        host.fail_url.store(true, Ordering::SeqCst);
        let mut pb = playback();
        *host.stop_on_url.lock().unwrap() = Some(Arc::clone(&pb.stopped));
        let mut u = UrlCommand {
            url: "https://x".into(),
        };
        run(&mut u, &host, &mut pb);

        let host = MockHost::new(10, 10);
        host.fail_url.store(true, Ordering::SeqCst);
        let mut pb = playback();
        let mut u = UrlCommand {
            url: "https://x".into(),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut u, &host, &mut pb);
        }));
        assert!(result.is_err(), "launch failure without stop must surface");
    }

    /// An OPEN URL launch failure must name the address it failed
    /// on: the backend errors are bare launcher/shell reports
    /// ("launcher exited with exit status: 1", "ShellExecute
    /// failed (31)"), so in a macro with several OPEN URL commands
    /// the playback error dialog gave no way to tell which address
    /// failed — the same bare-error shape COPY FILE / DELETE FILE
    /// were fixed for. An empty/whitespace target is refused
    /// before launching, and stays silent after a stop like every
    /// other entry gate.
    #[test]
    fn open_url_launch_failure_names_the_address() {
        let host = MockHost::new(10, 10);
        host.fail_url.store(true, Ordering::SeqCst);
        let mut pb = playback();
        let url = "https://example.com/no-handler-here";
        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut UrlCommand { url: url.into() }, &host, &mut pb);
        }))
        .expect_err("launch failure must surface");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        assert!(
            message.contains(url),
            "error must name the address, got: {message}"
        );
        assert!(
            message.contains("launcher exited with exit status: 1"),
            "error must keep the backend detail, got: {message}"
        );

        // Empty/whitespace targets never reach the launcher.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for url in ["", "   "] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(
                    &mut UrlCommand { url: url.into() },
                    &host,
                    &mut pb,
                );
            }));
            assert!(result.is_err(), "empty target {url:?} must error");
        }
        assert!(host.opened_urls.lock().unwrap().is_empty());
        // ...but after a stop the same empty target stays silent.
        pb.stopped.store(true, Ordering::SeqCst);
        run(&mut UrlCommand { url: String::new() }, &host, &mut pb);
    }

    #[test]
    fn open_url_with_control_characters_fails_without_launching() {
        // Regression: a hand-edited macro could carry a NUL or a
        // tab inside the URL past the edit dialog's validation; the
        // launcher/browser would then open a different target than
        // the one shown (NUL truncation, tab-stripping before `@`).
        // Playback must fail like a launch error and launch nothing,
        // while scheme/local-path targets stay unrestricted.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for url in [
            "https://example.com/\0evil",
            "https://good.example\t@evil.example",
        ] {
            let mut u = UrlCommand { url: url.into() };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&mut u, &host, &mut pb);
            }));
            assert!(result.is_err(), "{url:?} should fail playback");
        }
        assert!(host.opened_urls.lock().unwrap().is_empty());
        // A handler scheme and a local path still dispatch verbatim.
        for url in ["mailto:a@example.com", "~/page.html"] {
            let mut u = UrlCommand { url: url.into() };
            run(&mut u, &host, &mut pb);
        }
        assert_eq!(
            *host.opened_urls.lock().unwrap(),
            ["mailto:a@example.com", "~/page.html"]
        );
    }

    #[test]
    fn shutdown_and_vpn_do_not_fire_after_stop() {
        // Same boundary race as OPEN URL/FILE, with worse side
        // effects: a stop landing just before SHUTDOWN must not
        // power the machine off, and a stop before DIAL-UP/VPN
        // must not start a dial the user just aborted.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::SeqCst);
        for code in [1, 2, 3, 4] {
            let mut c = ShutdownCommand { shut_type: code };
            run(&mut c, &host, &mut pb);
        }
        let mut r = RasCommand {
            connection_name: "VPN".into(),
        };
        run(&mut r, &host, &mut pb);
        assert!(host.shutdown_codes.lock().unwrap().is_empty());
        assert!(!host.locked.load(Ordering::SeqCst));
        assert!(host.vpn.lock().unwrap().is_empty());
    }

    #[test]
    fn vpn_empty_or_nul_name_errors_without_dialing() {
        // The dialog rejects a blank name, but a hand-edited file
        // can carry `RASCONNECT : ` or an embedded NUL. Playback
        // must fail clearly and dial nothing — on Windows the
        // NUL form would otherwise truncate and dial the prefix.
        // A stop already set stays silent, like every other
        // command's entry gate.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for name in [
            "",
            "Office\0Other",
            " \u{200B} ",
            "\u{202A}\u{FEFF}",
            "\u{2800}",
        ] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(
                    &mut RasCommand {
                        connection_name: name.into(),
                    },
                    &host,
                    &mut pb,
                );
            }));
            assert!(result.is_err(), "name {name:?} must error");
        }
        assert!(host.vpn.lock().unwrap().is_empty());
        pb.stopped.store(true, Ordering::SeqCst);
        run(
            &mut RasCommand {
                connection_name: String::new(),
            },
            &host,
            &mut pb,
        );
        assert!(host.vpn.lock().unwrap().is_empty());
    }

    #[test]
    fn message_box_and_window_ops_do_not_fire_after_stop() {
        // Same boundary race as OPEN URL/SHUTDOWN: a stop landing
        // just before these commands must not pop a blocking modal
        // the user has to dismiss, close/switch/move a window
        // after the abort, or queue the unsupported-regex warning
        // for an operation that never ran.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::SeqCst);
        run(
            &mut MessageBoxCommand {
                message_text: "hi".into(),
            },
            &host,
            &mut pb,
        );
        run(
            &mut CloseWindowCommand {
                window_caption: "(?(a|b)c|d)Notepad".into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        run(
            &mut SwitchToWindowCommand {
                window_caption: "Notepad".into(),
                treat_as_regex: false,
            },
            &host,
            &mut pb,
        );
        run(
            &mut MoveWindowCommand {
                window_caption: "Notepad".into(),
                treat_as_regex: false,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            },
            &host,
            &mut pb,
        );
        assert!(pb.messages.lock().unwrap().is_empty());
        assert!(host.window_ops.lock().unwrap().is_empty());
        assert!(host.backend_warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn window_ops_do_not_fire_when_stop_lands_during_regex_warning() {
        // The unsupported-regex warning is queued before the
        // backend op: a stop landing while it queues (the pattern
        // compile / warn-once claim in between) must not still
        // close/switch/move the window after the abort.
        for make in [
            (|caption: String| {
                Box::new(CloseWindowCommand {
                    window_caption: caption,
                    treat_as_regex: true,
                }) as Box<dyn MacroCommand>
            }) as fn(String) -> Box<dyn MacroCommand>,
            |caption: String| {
                Box::new(SwitchToWindowCommand {
                    window_caption: caption,
                    treat_as_regex: true,
                }) as Box<dyn MacroCommand>
            },
            |caption: String| {
                Box::new(MoveWindowCommand {
                    window_caption: caption,
                    treat_as_regex: true,
                    state: 0,
                    rect: Rect::new(0, 0, 10, 10),
                }) as Box<dyn MacroCommand>
            },
        ] {
            let host = MockHost::new(10, 10);
            let mut pb = playback();
            *host.stop_on_warning.lock().unwrap() = Some(pb.stopped.clone());
            let mut cmd = make("(?(a|b)c|d)Notepad".into());
            run(&mut *cmd, &host, &mut pb);
            assert!(
                host.window_ops.lock().unwrap().is_empty(),
                "{} fired after stop",
                cmd.command_name()
            );
            // The warning itself was queued before the stop
            // landed, so it stands; only the op is suppressed.
            assert_eq!(host.backend_warnings.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn copy_file_does_not_overwrite_after_stop() {
        // A stop landing just before COPY FILE must leave the
        // destination untouched instead of overwriting it after
        // the abort.
        let dir = std::env::temp_dir().join(format!("misc-copy-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.bin");
        let dst = dir.join("dst.bin");
        std::fs::write(&src, b"new content").unwrap();
        std::fs::write(&dst, b"old content").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::SeqCst);
        let mut cp = CopyFileCommand {
            from_filename: src.to_string_lossy().into_owned(),
            to_filename: dst.to_string_lossy().into_owned(),
        };
        run(&mut cp, &host, &mut pb);
        assert_eq!(std::fs::read(&dst).unwrap(), b"old content");

        // Nor may it surface a copy error for a copy that never
        // ran: an unstatable source (here a symlink loop in a
        // parent component) errors during playback, but after a
        // stop the command must stay silent, like DELETE FILE's
        // read-only gate. The writer's own entry stop check sits
        // behind the source stat, so it never got to refuse.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
            let mut looped = CopyFileCommand {
                from_filename: dir
                    .join("loop")
                    .join("file.txt")
                    .to_string_lossy()
                    .into_owned(),
                to_filename: dst.to_string_lossy().into_owned(),
            };
            run(&mut looped, &host, &mut pb);
            assert_eq!(std::fs::read(&dst).unwrap(), b"old content");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_file_does_not_delete_after_stop() {
        // Same boundary race as COPY FILE/SHUTDOWN: a stop landing
        // just before DELETE FILE must leave the file in place
        // instead of deleting it after the abort — and must not
        // surface the read-only error for a delete that never ran.
        let dir = std::env::temp_dir().join(format!("misc-delete-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::SeqCst);
        run(
            &mut DeleteFileCommand {
                filename: victim.to_string_lossy().into_owned(),
            },
            &host,
            &mut pb,
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Playback host whose stop flag flips after a fixed number
    /// of `is_stopped` polls, so a test can land the stop between
    /// a file command's entry gate and the syscall whose failure
    /// it would otherwise surface.
    struct StopAfterPolls {
        polls: std::sync::atomic::AtomicUsize,
        false_polls: usize,
    }
    impl PlaybackHost for StopAfterPolls {
        fn is_stopped(&self) -> bool {
            self.polls.fetch_add(1, Ordering::SeqCst) >= self.false_polls
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {}
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
        fn show_message(&self, _text: &str) {}
    }
    fn stop_after(false_polls: usize) -> StopAfterPolls {
        StopAfterPolls {
            polls: std::sync::atomic::AtomicUsize::new(0),
            false_polls,
        }
    }

    /// A stop landing *during* DELETE FILE / COPY FILE — after
    /// the entry gate, while the stat / removal / writer is in
    /// flight — must not pop the playback error dialog when that
    /// step then fails, and must not retry the delete through
    /// its fallback. The entry gate alone left every one of
    /// these panic paths ungated. Failures with no stop still
    /// surface (pinned by the unstatable-path and read-only
    /// tests, and the copy-onto-a-directory case below).
    #[cfg(unix)]
    #[test]
    fn delete_and_copy_file_errors_after_mid_command_stop_stay_silent() {
        let dir = std::env::temp_dir().join(format!("misc-file-midstop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
        let looped = dir.join("loop").join("file.txt");
        let host = MockHost::new(10, 10);

        // Stop lands during the stat (only the entry poll reads
        // false): the unstatable-path error stays silent for
        // both commands.
        run(
            &mut DeleteFileCommand {
                filename: looped.to_string_lossy().into_owned(),
            },
            &host,
            &mut stop_after(1),
        );
        let dst = dir.join("dst.txt");
        run(
            &mut CopyFileCommand {
                from_filename: looped.to_string_lossy().into_owned(),
                to_filename: dst.to_string_lossy().into_owned(),
            },
            &host,
            &mut stop_after(1),
        );
        assert!(!dst.exists());

        // Stop lands while the copy writer is in flight (entry
        // poll and the writer's own entry poll read false): a
        // writer failure — here the destination is an existing
        // directory — stays silent instead of surfacing.
        let src = dir.join("src.txt");
        std::fs::write(&src, b"data").unwrap();
        let dst_dir = dir.join("dst-dir");
        std::fs::create_dir_all(&dst_dir).unwrap();
        run(
            &mut CopyFileCommand {
                from_filename: src.to_string_lossy().into_owned(),
                to_filename: dst_dir.to_string_lossy().into_owned(),
            },
            &host,
            &mut stop_after(2),
        );
        assert!(dst_dir.is_dir(), "destination directory untouched");
        assert_eq!(std::fs::read(&src).unwrap(), b"data");

        // The same writer failure with no stop still surfaces.
        let mut pb = playback();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &mut CopyFileCommand {
                    from_filename: src.to_string_lossy().into_owned(),
                    to_filename: dst_dir.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
        }));
        assert!(
            result.is_err(),
            "COPY FILE onto a directory must error without a stop"
        );

        // Stop lands during the removal attempt (entry, post-stat
        // and pre-remove polls read false): the removal failure
        // stays silent. `/proc/self/mem` stats as a writable
        // regular file whose unlink the kernel refuses, even as
        // root, so the failure is deterministic on Linux.
        #[cfg(target_os = "linux")]
        run(
            &mut DeleteFileCommand {
                filename: "/proc/self/mem".to_string(),
            },
            &host,
            &mut stop_after(3),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_maps_to_original_host_codes() {
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        // ShutdownType discriminants 1=ShutDown 2=Reboot 3=LogOff 4=Lock.
        for (code, expected) in [(1, 1), (2, 2), (3, 0)] {
            let mut c = ShutdownCommand { shut_type: code };
            run(&mut c, &host, &mut pb);
            assert_eq!(host.shutdown_codes.lock().unwrap().last(), Some(&expected));
        }
        let mut c = ShutdownCommand { shut_type: 4 };
        run(&mut c, &host, &mut pb);
        assert!(host.locked.load(Ordering::SeqCst));
        assert_eq!(host.shutdown_codes.lock().unwrap().len(), 3);
        // Out-of-range value: parses, inert at playback (C# enum cast).
        let mut c = ShutdownCommand { shut_type: 9 };
        run(&mut c, &host, &mut pb);
        assert_eq!(host.shutdown_codes.lock().unwrap().len(), 3);
    }

    #[test]
    fn close_and_switch_window_dispatch() {
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let mut c = CloseWindowCommand {
            window_caption: "A : B".into(),
            treat_as_regex: true,
        };
        run(&mut c, &host, &mut pb);
        let mut s = SwitchToWindowCommand {
            window_caption: "N".into(),
            treat_as_regex: false,
        };
        run(&mut s, &host, &mut pb);
        assert_eq!(
            *host.window_ops.lock().unwrap(),
            ["close:A : B".to_string(), "switch:N".to_string()]
        );
    }

    #[test]
    fn window_ops_blank_caption_error_without_acting() {
        // The edit dialogs reject a blank caption, but a
        // hand-edited file can carry `CLOSE WINDOW :  : 0` (or a
        // spaces-only caption). The blank pattern matches an
        // arbitrary titled window, so playback must fail clearly
        // and touch no window — in both regex modes, for all
        // three commands. A stop already set stays silent. A
        // caption of only collation-ignorable chars (soft hyphen,
        // zero-width space — paste artefacts) names nothing the
        // same way: invisible in the list, it matched no real
        // title and the command silently did nothing instead of
        // erroring like the blank it looks like.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for caption in ["", "   ", "\t", "\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}"] {
            for regex in [false, true] {
                for result in [
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut CloseWindowCommand {
                                window_caption: caption.into(),
                                treat_as_regex: regex,
                            },
                            &host,
                            &mut pb,
                        );
                    })),
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut SwitchToWindowCommand {
                                window_caption: caption.into(),
                                treat_as_regex: regex,
                            },
                            &host,
                            &mut pb,
                        );
                    })),
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut MoveWindowCommand {
                                window_caption: caption.into(),
                                treat_as_regex: regex,
                                state: 0,
                                rect: Rect::new(0, 0, 10, 10),
                            },
                            &host,
                            &mut pb,
                        );
                    })),
                ] {
                    assert!(result.is_err(), "caption {caption:?} regex={regex}");
                }
            }
        }
        assert!(host.window_ops.lock().unwrap().is_empty());
        assert!(host.backend_warnings.lock().unwrap().is_empty());
        pb.stopped.store(true, Ordering::SeqCst);
        run(
            &mut CloseWindowCommand {
                window_caption: String::new(),
                treat_as_regex: false,
            },
            &host,
            &mut pb,
        );
        assert!(host.window_ops.lock().unwrap().is_empty());
    }

    #[test]
    fn window_ops_nul_caption_error_without_acting() {
        // The edit dialogs reject a NUL in the caption, but a
        // hand-edited file can carry one (a middle field, so it
        // round-trips save/reload). No window title contains a
        // NUL, so the command could only silently do nothing;
        // playback fails clearly and touches no window, in both
        // regex modes, for all three commands. A stop already
        // set stays silent.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for caption in ["\0Notepad", "Note\0pad", "Notepad\0"] {
            for regex in [false, true] {
                for result in [
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut CloseWindowCommand {
                                window_caption: caption.into(),
                                treat_as_regex: regex,
                            },
                            &host,
                            &mut pb,
                        );
                    })),
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut SwitchToWindowCommand {
                                window_caption: caption.into(),
                                treat_as_regex: regex,
                            },
                            &host,
                            &mut pb,
                        );
                    })),
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut MoveWindowCommand {
                                window_caption: caption.into(),
                                treat_as_regex: regex,
                                state: 0,
                                rect: Rect::new(0, 0, 10, 10),
                            },
                            &host,
                            &mut pb,
                        );
                    })),
                ] {
                    assert!(result.is_err(), "caption {caption:?} regex={regex}");
                }
            }
        }
        assert!(host.window_ops.lock().unwrap().is_empty());
        assert!(host.backend_warnings.lock().unwrap().is_empty());
        pb.stopped.store(true, Ordering::SeqCst);
        run(
            &mut CloseWindowCommand {
                window_caption: "Note\0pad".into(),
                treat_as_regex: false,
            },
            &host,
            &mut pb,
        );
        assert!(host.window_ops.lock().unwrap().is_empty());
    }

    #[test]
    fn window_ops_regex_nul_alternation_act_instead_of_erroring() {
        // A regex that can match without the literal NUL —
        // a NUL-free alternation branch, grouped or optional
        // spelling — matches a real title, so all three
        // commands act instead of failing on the NUL; the
        // same caption without regex mode still errors
        // (see `window_ops_nul_caption_error_without_acting`).
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        run(
            &mut CloseWindowCommand {
                window_caption: "Notepad|\0x".into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        run(
            &mut SwitchToWindowCommand {
                window_caption: "Notepad|\0x".into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        run(
            &mut MoveWindowCommand {
                window_caption: "Notepad|\0x".into(),
                treat_as_regex: true,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            },
            &host,
            &mut pb,
        );
        run(
            &mut CloseWindowCommand {
                window_caption: "(?:Notepad|\0x)".into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        run(
            &mut CloseWindowCommand {
                window_caption: "Notepad\0?".into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        let ops = host.window_ops.lock().unwrap().clone();
        assert_eq!(ops.len(), 5, "ops: {ops:?}");
        assert!(ops[0].starts_with("close:Notepad|"), "ops: {ops:?}");
        assert!(ops[1].starts_with("switch:Notepad|"), "ops: {ops:?}");
        assert!(ops[2].starts_with("move:Notepad|"), "ops: {ops:?}");
        assert!(host.backend_warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn window_ops_unsupported_regex_queue_warn_once_key() {
        // CLOSE/SWITCH/MOVE with a pattern no engine here can
        // evaluate used to log to stderr per execution in the
        // backend find_window (twice for MOVE, never on macOS).
        // The command layer now queues the warn-once GUI warning
        // under a per-pattern key with a command-free message —
        // the host gate dedupes by key + message, so the same
        // pattern via CLOSE, SWITCH and MOVE warns once in total,
        // not once per command — while the op
        // still dispatches (backend no-match) and valid/literal
        // captions queue nothing.
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let pat = "(?(a|b)c|d)Notepad";
        for _ in 0..2 {
            run(
                &mut CloseWindowCommand {
                    window_caption: pat.into(),
                    treat_as_regex: true,
                },
                &host,
                &mut pb,
            );
        }
        run(
            &mut SwitchToWindowCommand {
                window_caption: pat.into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        run(
            &mut MoveWindowCommand {
                window_caption: pat.into(),
                treat_as_regex: true,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            },
            &host,
            &mut pb,
        );
        // Valid regex and literal mode: no warning.
        run(
            &mut CloseWindowCommand {
                window_caption: "Note.*".into(),
                treat_as_regex: true,
            },
            &host,
            &mut pb,
        );
        run(
            &mut CloseWindowCommand {
                window_caption: pat.into(),
                treat_as_regex: false,
            },
            &host,
            &mut pb,
        );
        let warnings = host.backend_warnings.lock().unwrap();
        let keys: Vec<&str> = warnings.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                format!("unmatchable-window-regex:{pat}"),
                format!("unmatchable-window-regex:{pat}"),
                format!("unmatchable-window-regex:{pat}"),
                format!("unmatchable-window-regex:{pat}"),
            ]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
        );
        assert!(warnings
            .iter()
            .all(|(_, m)| m.contains("treating as no match")));
        // Identical messages too: key alone would not dedupe in
        // the real gate, whose identity is key + message.
        assert!(warnings.iter().all(|(_, m)| m == &warnings[0].1));
        // Every op still dispatched to the host.
        assert_eq!(host.window_ops.lock().unwrap().len(), 6);
    }

    #[test]
    fn delete_and_copy_file_swallow_errors() {
        let dir = std::env::temp_dir().join(format!("misc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        std::fs::write(&src, b"data").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();

        let mut d = DeleteFileCommand {
            filename: dir.join("missing").to_string_lossy().into_owned(),
        };
        run(&mut d, &host, &mut pb); // missing file: no panic

        let mut cp = CopyFileCommand {
            from_filename: src.to_string_lossy().into_owned(),
            to_filename: dst.to_string_lossy().into_owned(),
        };
        run(&mut cp, &host, &mut pb);
        assert_eq!(std::fs::read(&dst).unwrap(), b"data");

        // same from/to -> no-op
        let mut same = CopyFileCommand {
            from_filename: src.to_string_lossy().into_owned(),
            to_filename: src.to_string_lossy().into_owned(),
        };
        run(&mut same, &host, &mut pb);
        assert_eq!(std::fs::read(&src).unwrap(), b"data");

        // Same file via a different spelling must also be a no-op:
        // fs::copy onto the same inode truncates before reading and
        // would silently empty the file.
        let mut dotted = CopyFileCommand {
            from_filename: src.to_string_lossy().into_owned(),
            to_filename: dir.join("./src.txt").to_string_lossy().into_owned(),
        };
        run(&mut dotted, &host, &mut pb);
        assert_eq!(std::fs::read(&src).unwrap(), b"data");

        #[cfg(unix)]
        {
            // Destination symlink pointing back at the source.
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&src, &link).unwrap();
            let mut via_link = CopyFileCommand {
                from_filename: src.to_string_lossy().into_owned(),
                to_filename: link.to_string_lossy().into_owned(),
            };
            run(&mut via_link, &host, &mut pb);
            assert_eq!(std::fs::read(&src).unwrap(), b"data");

            // Destination hard link to the source.
            let hard = dir.join("hard.txt");
            std::fs::hard_link(&src, &hard).unwrap();
            let mut via_hard = CopyFileCommand {
                from_filename: src.to_string_lossy().into_owned(),
                to_filename: hard.to_string_lossy().into_owned(),
            };
            run(&mut via_hard, &host, &mut pb);
            assert_eq!(std::fs::read(&src).unwrap(), b"data");
        }

        let mut del = DeleteFileCommand {
            filename: src.to_string_lossy().into_owned(),
        };
        run(&mut del, &host, &mut pb);
        assert!(!src.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reserved Windows device stems are ordinary file names off
    /// Windows: the mangled-name refusal is Windows-only, so COPY
    /// FILE onto `nul.txt` and DELETE FILE of `con.txt` must keep
    /// working here.
    #[cfg(not(windows))]
    #[test]
    fn copy_and_delete_reserved_names_stay_legal_off_windows() {
        let dir = std::env::temp_dir().join(format!("misc-reserved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.txt");
        std::fs::write(&src, b"data").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();

        let nul = dir.join("nul.txt");
        run(
            &mut CopyFileCommand {
                from_filename: src.to_string_lossy().into_owned(),
                to_filename: nul.to_string_lossy().into_owned(),
            },
            &host,
            &mut pb,
        );
        assert_eq!(std::fs::read(&nul).unwrap(), b"data");

        let con = dir.join("con.txt");
        std::fs::write(&con, b"x").unwrap();
        run(
            &mut DeleteFileCommand {
                filename: con.to_string_lossy().into_owned(),
            },
            &host,
            &mut pb,
        );
        assert!(!con.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// DELETE FILE must remove the directory entry the user named,
    /// not only entries that resolve to a regular file: a dangling
    /// symlink or a symlink to a directory is still a file entry
    /// (`File.Delete` removes the link itself), but `Path::is_file`
    /// follows the link, so both silently survived playback. A real
    /// directory and a missing path stay silent no-ops.
    #[cfg(unix)]
    #[test]
    fn delete_file_removes_dangling_and_dir_symlinks() {
        let dir = std::env::temp_dir().join(format!("misc-del-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("realdir")).unwrap();
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("dangling")).unwrap();
        std::os::unix::fs::symlink(dir.join("realdir"), dir.join("dirlink")).unwrap();
        // Windows-separator spelling of a dangling link in a subdir:
        // neither spelling `exists()` (the target is gone), so the
        // separator translation must not strand the delete either.
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("sub").join("dangling")).unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for name in [
            dir.join("dangling").to_string_lossy().into_owned(),
            dir.join("dirlink").to_string_lossy().into_owned(),
            format!("{}\\\\sub\\\\dangling", dir.display()),
            // Real directory / missing path: silent no-op, no panic.
            dir.join("realdir").to_string_lossy().into_owned(),
            dir.join("missing").to_string_lossy().into_owned(),
        ] {
            run(&mut DeleteFileCommand { filename: name }, &host, &mut pb);
        }
        assert!(std::fs::symlink_metadata(dir.join("dangling")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("dirlink")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("sub").join("dangling")).is_err());
        assert!(dir.join("realdir").is_dir(), "real directory must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trailing separator (`file.txt/`, `file.txt/.`, the
    /// Windows-authored `sub\file.txt\`) names the same entry, but
    /// stat'ing it fails with ENOTDIR — folded into the missing
    /// case, so DELETE FILE silently deleted nothing and playback
    /// continued against the stale file. A directory symlink with
    /// a trailing separator stat'ed as the target directory and
    /// likewise survived, though the plain spelling removes the
    /// link. Heal the spelling like the recent-files list does; a
    /// real directory and a missing path stay silent no-ops, and a
    /// literal backslash-named file keeps winning on Unix.
    #[cfg(unix)]
    #[test]
    fn delete_file_heals_trailing_separator_spellings() {
        let dir = std::env::temp_dir().join(format!("misc-del-trailsep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("realdir")).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["file.txt", "dotted.txt", "target.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join("sub").join("win.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("target.txt"), dir.join("filelink")).unwrap();
        std::os::unix::fs::symlink(dir.join("realdir"), dir.join("dirlink")).unwrap();
        // Literal backslash name plus a plain sibling: the literal
        // spelling names a real entry and must win.
        std::fs::write(dir.join("lit\\"), b"literal").unwrap();
        std::fs::write(dir.join("lit"), b"plain").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        for name in [
            format!("{}/file.txt/", dir.display()),
            format!("{}/dotted.txt/.", dir.display()),
            format!("{}/filelink/", dir.display()),
            format!("{}/dirlink//", dir.display()),
            format!("{}\\sub\\win.txt\\", dir.display()),
            format!("{}/lit\\", dir.display()),
            // Real directory / missing path: silent no-op, no panic.
            format!("{}/realdir/", dir.display()),
            format!("{}/missing/", dir.display()),
        ] {
            run(&mut DeleteFileCommand { filename: name }, &host, &mut pb);
        }
        assert!(!dir.join("file.txt").exists(), "file.txt/ must delete");
        assert!(!dir.join("dotted.txt").exists(), "dotted.txt/. must delete");
        assert!(
            std::fs::symlink_metadata(dir.join("filelink")).is_err(),
            "filelink/ must remove the link"
        );
        assert!(dir.join("target.txt").exists(), "link target must survive");
        assert!(
            std::fs::symlink_metadata(dir.join("dirlink")).is_err(),
            "dirlink// must remove the link"
        );
        assert!(dir.join("realdir").is_dir(), "real directory must survive");
        assert!(
            !dir.join("sub").join("win.txt").exists(),
            "Windows-separator trailing-backslash spelling must delete"
        );
        assert!(
            !dir.join("lit\\").exists(),
            "literal backslash file must delete"
        );
        assert!(dir.join("lit").exists(), "plain sibling must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path that cannot even be stat'ed for a reason other than
    /// "it is not there" (here: a symlink loop in a parent
    /// component; an unsearchable parent directory is the same
    /// class) must surface as a playback error, not a silent
    /// no-op: DELETE FILE reported success while deleting nothing,
    /// and COPY FILE likewise skipped the copy, so later commands
    /// ran against the stale file. A genuinely missing path (or
    /// one under a regular file) stays a silent no-op.
    #[cfg(unix)]
    #[test]
    fn delete_and_copy_surface_unstatable_path_errors() {
        let dir = std::env::temp_dir().join(format!("misc-unstatable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
        std::fs::write(dir.join("plain"), b"x").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let looped = dir.join("loop").join("file.txt");

        let del = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &mut DeleteFileCommand {
                    filename: looped.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
        }));
        assert!(
            del.is_err(),
            "DELETE FILE through a symlink loop must error"
        );

        let dst = dir.join("dst.txt");
        let cp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &mut CopyFileCommand {
                    from_filename: looped.to_string_lossy().into_owned(),
                    to_filename: dst.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
        }));
        assert!(cp.is_err(), "COPY FILE from a symlink loop must error");
        assert!(!dst.exists(), "failed copy must not create the destination");

        // Missing paths, and paths under a regular file, stay silent.
        for name in [dir.join("missing.txt"), dir.join("plain").join("file.txt")] {
            run(
                &mut DeleteFileCommand {
                    filename: name.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
            run(
                &mut CopyFileCommand {
                    from_filename: name.to_string_lossy().into_owned(),
                    to_filename: dst.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
        }
        assert!(!dst.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// DELETE FILE on a read-only regular file must error and keep
    /// the file: `File.Delete` throws on one and COPY FILE's writer
    /// refuses a read-only destination, but Unix `remove_file`
    /// only needs a writable parent, so the protected file was
    /// silently unlinked and playback continued as if the delete
    /// had been allowed. A symlink to a read-only file is only a
    /// link removal and must still proceed.
    #[test]
    fn delete_file_readonly_errors_and_keeps_file() {
        let dir = std::env::temp_dir().join(format!("misc-del-readonly-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let protected = dir.join("protected.txt");
        std::fs::write(&protected, b"keep").unwrap();
        let mut perms = std::fs::metadata(&protected).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&protected, perms).unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &mut DeleteFileCommand {
                    filename: protected.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
        }));
        assert!(
            result.is_err(),
            "DELETE FILE on a read-only file must error"
        );
        assert_eq!(
            std::fs::read(&protected).unwrap(),
            b"keep",
            "the read-only file must survive"
        );

        #[cfg(unix)]
        {
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&protected, &link).unwrap();
            run(
                &mut DeleteFileCommand {
                    filename: link.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
            assert!(
                std::fs::symlink_metadata(&link).is_err(),
                "removing a symlink to a read-only file must proceed"
            );
            assert_eq!(std::fs::read(&protected).unwrap(), b"keep");
        }

        let mut perms = std::fs::metadata(&protected).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&protected, perms).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DELETE FILE failure must name the path it failed on: the
    /// stat/removal errors are bare OS errors ("Too many levels of
    /// symbolic links (os error 40)", "Permission denied (os error
    /// 13)"), so in a macro with several deletes the playback error
    /// dialog gave no way to tell which delete failed. An empty
    /// path stays a silent no-op, like a missing one.
    #[test]
    fn delete_file_errors_name_the_path() {
        let dir = std::env::temp_dir().join(format!("misc-del-errctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let panic_message = |result: Result<(), Box<dyn std::any::Any + Send>>| {
            let payload = result.expect_err("DELETE FILE must error");
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        };

        run(
            &mut DeleteFileCommand {
                filename: String::new(),
            },
            &host,
            &mut pb,
        );

        // Unstatable path (symlink loop in a parent): names it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
            let looped = dir.join("loop").join("file.txt");
            let message = panic_message(std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| {
                    run(
                        &mut DeleteFileCommand {
                            filename: looped.to_string_lossy().into_owned(),
                        },
                        &host,
                        &mut pb,
                    );
                }),
            ));
            assert!(
                message.contains(&looped.to_string_lossy().into_owned()),
                "error must name the unstatable path, got: {message}"
            );
        }

        // Removal itself refused (a procfs entry stats as a plain
        // writable file but can never be unlinked): names it, and
        // the entry survives.
        #[cfg(target_os = "linux")]
        {
            let proc_file = Path::new("/proc/sys/kernel/hostname");
            if proc_file.is_file()
                && !std::fs::metadata(proc_file)
                    .unwrap()
                    .permissions()
                    .readonly()
            {
                let message = panic_message(std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(|| {
                        run(
                            &mut DeleteFileCommand {
                                filename: proc_file.to_string_lossy().into_owned(),
                            },
                            &host,
                            &mut pb,
                        );
                    }),
                ));
                assert!(
                    message.contains("/proc/sys/kernel/hostname"),
                    "error must name the undeletable path, got: {message}"
                );
                assert!(proc_file.exists(), "refused delete must keep the entry");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trailing separator on the COPY FILE source (`file.txt/`,
    /// `file.txt/.`, the Windows-authored `sub\file.txt\`) names
    /// the same entry, but stat'ing it fails with ENOTDIR, which
    /// folded into the missing-source case — the copy silently
    /// never happened (DELETE FILE already healed the spelling;
    /// this command did not). A directory, a dangling symlink
    /// and a missing source stay silent no-ops, and the
    /// destination is never healed: a trailing separator there
    /// may mean a directory, so it errors instead of silently
    /// creating the stripped file.
    #[cfg(unix)]
    #[test]
    fn copy_file_heals_trailing_separator_source() {
        let dir = std::env::temp_dir().join(format!("misc-copy-trailsep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file.txt"), b"plain").unwrap();
        std::fs::write(dir.join("dotted.txt"), b"dotted").unwrap();
        std::fs::write(dir.join("sub").join("win.txt"), b"win").unwrap();
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("dangling")).unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();

        for (source, dest, expected) in [
            (format!("{}/file.txt/", dir.display()), "out1.txt", "plain"),
            (
                format!("{}/dotted.txt/.", dir.display()),
                "out2.txt",
                "dotted",
            ),
            (
                format!("{}\\\\sub\\\\win.txt\\\\", dir.display()),
                "out3.txt",
                "win",
            ),
        ] {
            run(
                &mut CopyFileCommand {
                    from_filename: source,
                    to_filename: dir.join(dest).to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
            assert_eq!(
                std::fs::read(dir.join(dest)).unwrap(),
                expected.as_bytes(),
                "{dest} must be copied from the trailing-separator source"
            );
        }

        // Directory / dangling / missing sources stay silent
        // no-ops and create nothing.
        for source in [
            format!("{}/sub/", dir.display()),
            format!("{}/dangling/", dir.display()),
            format!("{}/missing.txt/", dir.display()),
        ] {
            run(
                &mut CopyFileCommand {
                    from_filename: source,
                    to_filename: dir.join("never.txt").to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
            assert!(
                !dir.join("never.txt").exists(),
                "no-op source created a file"
            );
        }

        // The destination spelling is not healed.
        let dest = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &mut CopyFileCommand {
                    from_filename: dir.join("file.txt").to_string_lossy().into_owned(),
                    to_filename: format!("{}/fresh.txt/", dir.display()),
                },
                &host,
                &mut pb,
            );
        }));
        assert!(dest.is_err(), "trailing-separator destination must error");
        assert!(
            !dir.join("fresh.txt").exists(),
            "destination must not heal into the stripped file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// COPY FILE onto an existing destination must keep the
    /// destination's permissions: `fs::copy` truncates in place and
    /// then stamps the SOURCE mode on the destination, so copying a
    /// world-readable file over a private 0600 file silently widened
    /// it to 0644 (and a full disk mid-copy left a torn prefix where
    /// the old content had been — the copy now lands via the same
    /// tmp+rename writer as Save, so a failed copy leaves the old
    /// destination intact).
    #[cfg(unix)]
    #[test]
    fn copy_file_preserves_destination_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("misc-copy-perms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        std::fs::write(&src, b"new data").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&dst, b"secret").unwrap();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600)).unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let mut cp = CopyFileCommand {
            from_filename: src.to_string_lossy().into_owned(),
            to_filename: dst.to_string_lossy().into_owned(),
        };
        run(&mut cp, &host, &mut pb);
        assert_eq!(std::fs::read(&dst).unwrap(), b"new data");
        assert_eq!(
            std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o600,
            "COPY FILE must not widen the destination's permissions"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A COPY FILE failure must name the paths it failed on: the
    /// writer/stat errors are bare OS errors ("No such file or
    /// directory (os error 2)", "Permission denied (os error 13)"),
    /// so in a macro with several copies the playback error dialog
    /// gave no way to tell which copy — or which side of it —
    /// failed.
    #[test]
    fn copy_file_errors_name_the_paths() {
        let dir = std::env::temp_dir().join(format!("misc-copy-errctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.txt");
        std::fs::write(&src, b"data").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        let panic_message = |result: Result<(), Box<dyn std::any::Any + Send>>| {
            let payload = result.expect_err("COPY FILE must error");
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        };

        // Destination parent missing: the error names both paths.
        let dst = dir.join("gone").join("dst.txt");
        let message = panic_message(std::panic::catch_unwind(
            std::panic::AssertUnwindSafe(|| {
                run(
                    &mut CopyFileCommand {
                        from_filename: src.to_string_lossy().into_owned(),
                        to_filename: dst.to_string_lossy().into_owned(),
                    },
                    &host,
                    &mut pb,
                );
            }),
        ));
        assert!(
            message.contains(&src.to_string_lossy().into_owned()),
            "error must name the source, got: {message}"
        );
        assert!(
            message.contains(&dst.to_string_lossy().into_owned()),
            "error must name the destination, got: {message}"
        );
        assert!(!dir.join("gone").exists(), "missing parent not created");

        // Unstatable source (symlink loop): the error names it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
            let looped = dir.join("loop").join("file.txt");
            let message = panic_message(std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| {
                    run(
                        &mut CopyFileCommand {
                            from_filename: looped.to_string_lossy().into_owned(),
                            to_filename: dir.join("out.txt").to_string_lossy().into_owned(),
                        },
                        &host,
                        &mut pb,
                    );
                }),
            ));
            assert!(
                message.contains(&looped.to_string_lossy().into_owned()),
                "error must name the unstatable source, got: {message}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pin the quiet edges around COPY FILE: an empty or directory
    /// source is a silent no-op that leaves an existing destination
    /// untouched, an empty destination errors instead of copying
    /// somewhere unnamed, overwriting shrinks the destination to
    /// exactly the source bytes, and a dangling destination symlink
    /// is followed (its target is created, the link stays a link).
    #[test]
    fn copy_file_empty_and_directory_edges() {
        let dir = std::env::temp_dir().join(format!("misc-copy-edges-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("srcdir")).unwrap();
        let src = dir.join("src.txt");
        std::fs::write(&src, b"hi").unwrap();
        let dst = dir.join("dst.txt");
        std::fs::write(&dst, b"much longer old content").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();

        for from in ["", dir.join("srcdir").to_string_lossy().as_ref()] {
            run(
                &mut CopyFileCommand {
                    from_filename: from.to_string(),
                    to_filename: dst.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
            assert_eq!(
                std::fs::read(&dst).unwrap(),
                b"much longer old content",
                "no-op source {from:?} must leave the destination untouched"
            );
        }

        let empty_dst = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &mut CopyFileCommand {
                    from_filename: src.to_string_lossy().into_owned(),
                    to_filename: String::new(),
                },
                &host,
                &mut pb,
            );
        }));
        assert!(empty_dst.is_err(), "empty destination must error");

        // Overwrite shrinks to exactly the source bytes.
        run(
            &mut CopyFileCommand {
                from_filename: src.to_string_lossy().into_owned(),
                to_filename: dst.to_string_lossy().into_owned(),
            },
            &host,
            &mut pb,
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"hi");

        #[cfg(unix)]
        {
            let target = dir.join("target.txt");
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            run(
                &mut CopyFileCommand {
                    from_filename: src.to_string_lossy().into_owned(),
                    to_filename: link.to_string_lossy().into_owned(),
                },
                &host,
                &mut pb,
            );
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "dangling destination link must stay a link"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"hi");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A macro authored on Windows spells relative paths with `\`
    /// (`data\file.txt`). On Unix that spelling is one literal file
    /// name, so COPY/DELETE silently no-opped even when the intended
    /// file sat right there — while `IF FILE EXISTS` wildcards already
    /// split on both separators "so Windows-style paths behave like
    /// the specified on any host OS". The literal spelling must still
    /// win when a file really is named with a backslash.
    #[cfg(unix)]
    #[test]
    fn copy_and_delete_resolve_windows_separator_paths_on_unix() {
        let dir = std::env::temp_dir().join(format!("misc-winsep-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("src.txt"), b"data").unwrap();
        let host = MockHost::new(10, 10);
        let mut pb = playback();

        let mut cp = CopyFileCommand {
            from_filename: format!("{}\\sub\\src.txt", dir.display()),
            to_filename: format!("{}\\sub\\dst.txt", dir.display()),
        };
        run(&mut cp, &host, &mut pb);
        assert_eq!(
            std::fs::read(sub.join("dst.txt")).unwrap(),
            b"data",
            "COPY FILE with Windows separators must copy on Unix"
        );

        let mut del = DeleteFileCommand {
            filename: format!("{}\\sub\\dst.txt", dir.display()),
        };
        run(&mut del, &host, &mut pb);
        assert!(
            !sub.join("dst.txt").exists(),
            "DELETE FILE with Windows separators must delete on Unix"
        );

        // Literal backslash-named file wins over the translated path.
        std::fs::write(dir.join("lit\\name.txt"), b"literal").unwrap();
        std::fs::create_dir_all(dir.join("lit")).unwrap();
        std::fs::write(dir.join("lit").join("name.txt"), b"translated").unwrap();
        let mut del_lit = DeleteFileCommand {
            filename: format!("{}/lit\\name.txt", dir.display()),
        };
        run(&mut del_lit, &host, &mut pb);
        assert!(!dir.join("lit\\name.txt").exists());
        assert!(dir.join("lit").join("name.txt").exists());

        // Destination folder missing in both spellings: the copy
        // must error (the specified `File.Copy` throws
        // DirectoryNotFound, surfaced via the panic catch-all), not
        // silently create a literal `gone\\dst.txt` file in the
        // parent directory and report success.
        let mut orphan = CopyFileCommand {
            from_filename: sub.join("src.txt").to_string_lossy().into_owned(),
            to_filename: format!("{}\\gone\\dst.txt", dir.display()),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut orphan, &host, &mut pb);
        }));
        assert!(result.is_err(), "COPY FILE to a missing folder must error");
        assert!(
            !dir.join("gone\\dst.txt").exists(),
            "no literal backslash file may be created"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------- screen commands ----------

    #[test]
    fn find_pixel_command_moves_cursor_to_first_match() {
        let mut host = MockHost::solid(4, 2, 0x00FF00);
        host.set_pixel(2, 1, 0xFF0000);
        host.set_pixel(0, 0, 0xFF0000);
        let mut pb = playback();
        let mut c = FindPixelCommand {
            color: 0xFF0000,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        run(&mut c, &host, &mut pb);
        // Row-major first match is (0,0).
        assert_eq!(host.set_cursor_calls.lock().unwrap().last(), Some(&(0, 0)));
        assert_eq!(c.kind(), CommandKind::FindPixel);
    }

    #[test]
    fn find_pixel_and_image_do_not_move_cursor_after_stop() {
        // Stop pressed while the capture is in flight (portal frame
        // wait can block seconds): the match must not yank the cursor
        // after the user aborted playback. FIND IMAGE is already
        // covered by search_bitmap's per-row stop check; FIND PIXEL
        // had no stop check at all.
        let mut host = MockHost::solid(4, 2, 0x00FF00);
        host.set_pixel(2, 1, 0xFF0000);
        let mut pb = playback();
        pb.stopped.store(true, Ordering::Relaxed);
        let mut c = FindPixelCommand {
            color: 0xFF0000,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        run(&mut c, &host, &mut pb);
        assert!(host.set_cursor_calls.lock().unwrap().is_empty());

        let bmp = solid_bmp(1, 1, image::Rgb([255, 0, 0]));
        let mut c = FindImageCommand {
            image_bytes: Some(bmp),
            foreground_window_only: false,
            similarity: 0,
            search_region: None,
        };
        run(&mut c, &host, &mut pb);
        assert!(host.set_cursor_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn find_pixel_and_image_stopped_before_capture_never_capture() {
        // Stop landing before the command body runs (e.g. during the
        // previous command, observed only now) must not start a
        // capture at all: on Wayland-native the first capture can pop
        // the portal consent dialog and block seconds waiting for a
        // frame — after the user already aborted playback.
        let mut host = MockHost::solid(4, 2, 0x00FF00);
        host.set_pixel(2, 1, 0xFF0000);
        *host.cursor.lock().unwrap() = Some((1, 1));
        let mut pb = playback();
        pb.stopped.store(true, Ordering::Relaxed);
        let mut c = FindPixelCommand {
            color: 0xFF0000,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        run(&mut c, &host, &mut pb);
        assert_eq!(
            host.capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "FIND PIXEL captured after stop"
        );

        let bmp = solid_bmp(1, 1, image::Rgb([255, 0, 0]));
        let mut c = FindImageCommand {
            image_bytes: Some(bmp),
            foreground_window_only: false,
            similarity: 0,
            search_region: None,
        };
        run(&mut c, &host, &mut pb);
        assert_eq!(
            host.capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "FIND IMAGE captured after stop"
        );
        // No cursor-park either: the cursor never moved.
        assert!(host.set_cursor_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn find_image_stop_during_cursor_park_skips_capture_and_restores() {
        // Cursor inside the search region, so FIND IMAGE parks it and
        // waits 200 ms before capturing. Stop pressed in that window
        // must skip the capture (and not wait out the park delay
        // holding a parked cursor), but the cursor is still restored.
        let host = MockHost::solid(4, 4, 0x000000);
        *host.cursor.lock().unwrap() = Some((1, 1));
        let mut pb = playback();
        *host.stop_on_set_cursor.lock().unwrap() = Some(pb.stopped.clone());
        let bmp = solid_bmp(1, 1, image::Rgb([255, 0, 0]));
        let mut c = FindImageCommand {
            image_bytes: Some(bmp),
            foreground_window_only: false,
            similarity: 0,
            search_region: None,
        };
        run(&mut c, &host, &mut pb);
        assert_eq!(
            host.capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "FIND IMAGE captured after stop during cursor park"
        );
        assert_eq!(
            host.set_cursor_calls.lock().unwrap().last(),
            Some(&(1, 1)),
            "cursor must be restored after the aborted park"
        );
    }

    /// Encode a solid-colour WxH BMP via the `image` crate (test-only use
    /// of the engine's existing dep).
    fn solid_bmp(w: u32, h: u32, color: image::Rgb<u8>) -> Vec<u8> {
        use image::ImageFormat;
        let img = image::RgbImage::from_pixel(w, h, color);
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, ImageFormat::Bmp)
            .unwrap();
        buf.into_inner()
    }

    #[test]
    fn find_image_moves_cursor_to_match_center() {
        // 1x1 red template; screen has a red pixel at (2,3) on black.
        let bmp = solid_bmp(1, 1, image::Rgb([255, 0, 0]));
        let mut host = MockHost::solid(4, 4, 0x000000);
        host.set_pixel(2, 3, 0xFF0000);
        let mut pb = playback();
        let mut c = FindImageCommand {
            image_bytes: Some(bmp.clone()),
            foreground_window_only: false,
            similarity: 0,
            search_region: None,
        };
        run(&mut c, &host, &mut pb);
        // Match at capture (2,3): cursor -> 2 + 1/2 + 0 = 2, 3 + 1/2 + 0 = 3.
        assert_eq!(host.set_cursor_calls.lock().unwrap().last(), Some(&(2, 3)));
        assert_eq!(c.kind(), CommandKind::FindImage);

        // to_line round-trips the payload through canonical BMP re-encode.
        let line = c.to_line();
        assert!(line.starts_with("FIND IMAGE : "));
        assert!(line.ends_with(" : 0 : 0 : "));
        let payload = line
            .trim_start_matches("FIND IMAGE : ")
            .split(" : ")
            .next()
            .unwrap();
        let decoded = BASE64.decode(payload).unwrap();
        assert_eq!(decode_to_rgb24(&decoded).unwrap().rgb24, vec![255, 0, 0]);
        let _ = bmp;
    }

    #[test]
    fn find_image_undecodable_payload_skips_capture() {
        // ENG-4 / w8-screen-image #6: C# checks `ImageToFind == null`
        // FIRST and returns before any capture — an undecodable payload
        // (only reachable via the lenient UI-draft path; the parse path
        // rejects it in `try_from_base64`) must no-op with no
        // cursor-park / capture side-effects. The cursor sits inside the
        // search region, so the old capture-first order would park it.
        let host = MockHost::solid(4, 4, 0x000000);
        *host.cursor.lock().unwrap() = Some((1, 1));
        let mut pb = playback();
        let mut c = FindImageCommand {
            image_bytes: Some(b"not an image".to_vec()),
            foreground_window_only: false,
            similarity: 0,
            search_region: None,
        };
        run(&mut c, &host, &mut pb);
        assert!(host.set_cursor_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn find_image_parse_accepts_ico_and_truncated_bmp() {
        // ENG-4 remainder (AC27): the parse path validates with the specified
        // `Image.FromStream` acceptance set, not the strict image-crate
        // set — an ICO payload and a header-valid/truncated-raster BMP
        // must load instead of failing the whole `.mcr` parse, while
        // garbage still errors (mcr_parse.rs pins `"FIND IMAGE : Qk1G"`).
        use image::ImageFormat;
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([9, 8, 7])))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        let mut ico = Vec::new();
        ico.extend_from_slice(&0u16.to_le_bytes());
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.push(1);
        ico.push(1);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&24u16.to_le_bytes());
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&22u32.to_le_bytes());
        ico.extend_from_slice(&png);
        let b64 = BASE64.encode(&ico);
        let cmd = FindImageCommand::try_from_base64(&b64).unwrap();
        assert_eq!(cmd.image_bytes.as_deref(), Some(ico.as_slice()));

        // Truncated BMP: full 2x2 BMP with the raster cut after the
        // first file row.
        let full = solid_bmp(2, 2, image::Rgb([1, 2, 3]));
        let data_offset = u32::from_le_bytes(full[10..14].try_into().unwrap()) as usize;
        let truncated = &full[..data_offset + 8];
        let b64 = BASE64.encode(truncated);
        let cmd = FindImageCommand::try_from_base64(&b64).unwrap();
        assert_eq!(cmd.image_bytes.as_deref(), Some(truncated));

        // And IF IMAGE accepts the same payloads through its own
        // parse-path ctor.
        let b64 = BASE64.encode(&ico);
        assert!(crate::commands_if::IfImageCommand::try_from_base64(&b64).is_ok());
    }

    /// ENG-8: FIND PIXEL / FIND IMAGE must expose their stored state
    /// through `edit_dialog_fields` (EditFindPixelForm /
    /// EditFindImageForm) instead of the default `None`, and
    /// `apply_edit_dialog_fields` must write it back.
    #[test]
    fn find_pixel_dialog_fields_round_trip() {
        use crate::command::EditDialogFields;
        let mut c = FindPixelCommand {
            color: 0x112233,
            foreground_window_only: true,
            search_in_rect: true,
            rectangle_to_search_in: Rect::new(10, 20, 30, 40),
        };
        match c.edit_dialog_fields() {
            Some(EditDialogFields::FindPixel(f)) => {
                assert_eq!(f.color, 0x112233);
                assert!(f.foreground_window_only);
                assert!(f.search_in_rect);
                assert_eq!(f.rectangle_to_search_in, Rect::new(10, 20, 30, 40));
            }
            other => panic!("expected FindPixel dialog fields, got {other:?}"),
        }
        c.apply_edit_dialog_fields(&EditDialogFields::FindPixel(
            crate::command::FindPixelDialogFields {
                color: 0xFF0000,
                foreground_window_only: false,
                search_in_rect: false,
                rectangle_to_search_in: Rect::EMPTY,
            },
        ));
        assert_eq!(c.color, 0xFF0000);
        assert!(!c.foreground_window_only);
        assert!(!c.search_in_rect);
        assert_eq!(c.rectangle_to_search_in, Rect::EMPTY);
        assert_eq!(c.to_line(), "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0");
        // A mismatched variant must not touch the command.
        c.apply_edit_dialog_fields(&EditDialogFields::IfPixelFound(
            crate::command::IfPixelFoundDialogFields {
                color: 1,
                foreground_window_only: true,
                search_in_rect: true,
                rectangle_to_search_in: Rect::new(1, 2, 3, 4),
            },
        ));
        assert_eq!(c.color, 0xFF0000);
    }

    #[test]
    fn find_image_dialog_fields_round_trip() {
        use crate::command::EditDialogFields;
        let bmp = solid_bmp(1, 1, image::Rgb([0, 255, 0]));
        let mut c = FindImageCommand {
            image_bytes: Some(bmp.clone()),
            foreground_window_only: true,
            similarity: 42,
            search_region: Some(Rect::new(5, 6, 15, 26)),
        };
        match c.edit_dialog_fields() {
            Some(EditDialogFields::FindImage(f)) => {
                assert_eq!(f.image_bytes.as_deref(), Some(bmp.as_slice()));
                assert!(f.foreground_window_only);
                assert_eq!(f.similarity, 42);
                assert_eq!(f.search_region, Some(Rect::new(5, 6, 15, 26)));
            }
            other => panic!("expected FindImage dialog fields, got {other:?}"),
        }
        c.apply_edit_dialog_fields(&EditDialogFields::FindImage(
            crate::command::FindImageDialogFields {
                image_bytes: None,
                foreground_window_only: false,
                similarity: 7,
                search_region: None,
            },
        ));
        assert_eq!(c.image_bytes, None);
        assert!(!c.foreground_window_only);
        assert_eq!(c.similarity, 7);
        assert_eq!(c.search_region, None);
        assert_eq!(c.to_line(), "FIND IMAGE :  : 0 : 7 : ");
    }

    #[test]
    fn find_image_to_line_region_and_empty() {
        let b64 = "Qk1GAAAAAAAAADYAAAAoAAAAAgAAAAIAAAABABgAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAD/AAD/AAD/AAD/AAAAAA==";
        let mut c = FindImageCommand::from_base64(b64);
        c.foreground_window_only = true;
        c.similarity = 80;
        c.search_region = Some(Rect::new(10, 20, 110, 70));
        let line = c.to_line();
        assert!(line.contains(" : 1 : 80 : 10;20;100;50"));
        c.search_region = None;
        // Trailing " : " with empty region — verbatim C# output.
        assert!(c.to_line().ends_with(" : "));
        // Invalid base64 -> None payload -> empty base64 field.
        let bad = FindImageCommand::from_base64("!!!");
        assert!(bad.image_bytes.is_none());
        assert!(bad.to_line().starts_with("FIND IMAGE :  : "));
        let empty = FindImageCommand::from_base64("");
        assert!(empty.image_bytes.is_none());
    }

    #[test]
    fn run_csharp_default_template_and_to_line() {
        let c = RunCSharpCommand::default();
        assert_eq!(c.csharp_code, DEFAULT_CSHARP_CODE);
        assert_eq!(
            c.to_line(),
            "RUN CSHARP : public class Program{#crlf#}{{#crlf#}\tpublic static void Main(){#crlf#}\t{{#crlf#}\t\tSystem.Windows.Forms.MessageBox.Show(\"test\");{#crlf#}\t}{#crlf#}}"
        );
        // " :: " survives literally; {#crlf#} round-trips.
        let mut c2 = RunCSharpCommand {
            csharp_code: "a :: b\r\nc".into(),
        };
        assert_eq!(c2.to_line(), "RUN CSHARP : a :: b{#crlf#}c");
        let host = MockHost::new(10, 10);
        let mut pb = playback();
        run(&mut c2, &host, &mut pb);
        assert_eq!(
            pb.messages.lock().unwrap().as_slice(),
            [RUN_CSHARP_UNSUPPORTED_MESSAGE]
        );
    }

    #[test]
    fn run_csharp_failure_after_stop_stays_silent() {
        // A failure verdict arriving as stop lands during the
        // probe/build/run waits (child exits nonzero inside the
        // poll interval, ready drain tail, timeout kill) must not
        // pop the error dialog for an abort the user asked for.
        // Every failure outcome is suppressed once stopped, and
        // surfaces verbatim when playback is still running.
        use crate::csharp_runner::RunCSharpOutcome;
        let failures = [
            (
                RunCSharpOutcome::CompileError("Line 3: bad".to_string()),
                "Line 3: bad",
            ),
            (
                RunCSharpOutcome::Error("RUN CSHARP: build timed out".to_string()),
                "RUN CSHARP: build timed out",
            ),
            (
                RunCSharpOutcome::DotnetMissing,
                RUN_CSHARP_UNSUPPORTED_MESSAGE,
            ),
            (
                RunCSharpOutcome::NonZeroExit(3, "Unhandled exception.".to_string()),
                "RUN CSHARP exited with code 3\nUnhandled exception.",
            ),
            (
                RunCSharpOutcome::NonZeroExit(-1, String::new()),
                "RUN CSHARP exited with code -1",
            ),
        ];
        for (outcome, expected) in failures {
            assert_eq!(
                run_csharp_dialog_message(outcome, false).as_deref(),
                Some(expected)
            );
        }
        for outcome in [
            RunCSharpOutcome::CompileError("Line 3: bad".to_string()),
            RunCSharpOutcome::Error("RUN CSHARP: build timed out".to_string()),
            RunCSharpOutcome::DotnetMissing,
            RunCSharpOutcome::NonZeroExit(3, "Unhandled exception.".to_string()),
            RunCSharpOutcome::Executed,
            RunCSharpOutcome::Stopped,
        ] {
            assert_eq!(run_csharp_dialog_message(outcome, true), None);
        }
        assert_eq!(
            run_csharp_dialog_message(RunCSharpOutcome::Executed, false),
            None
        );
        assert_eq!(
            run_csharp_dialog_message(RunCSharpOutcome::Stopped, false),
            None
        );
    }

    /// Parse one line through the real `mcr` pipeline with only this
    /// module's factory registered, returning the command's `to_line()`.
    fn parse_to_line(line: &str) -> Option<String> {
        let factories: Vec<Box<dyn CommandParser>> = vec![Box::new(MiscCommandParser)];
        crate::mcr::parse_command_string(line, &factories)
            .ok()
            .flatten()
            .map(|p| p.command.lock().unwrap().to_line())
    }

    #[test]
    fn mcr_parse_roundtrips_fixture_lines() {
        for line in [
            "MESSAGE BOX : escaped :: colon inside",
            "OPEN WEBSITE : https://example.com/path?q=1&r=2#frag",
            "OPEN FILE : C:\\Tools\\app.exe : --flag value : 1",
            "DELETE FILE : /tmp/junk.tmp",
            "COPY FILE : C:\\src.dat : D:\\backup\\src.dat",
            "RASCONNECT : Work Dial-up",
            "SHUTDOWN : 4",
            "CLOSE WINDOW : Untitled :: Doc : 1",
            "SWITCH TO WINDOW : Window :: With :: Colons : 1",
            "MOVE WINDOW : Untitled :: - Notepad : 1 : 2 : 0 : 0 : 1024 : 768",
            "FIND PIXEL : 65280 : 0 : 1 : 100 : 200 : 300 : 400",
            "FIND PIXEL : 255 : 0 : 0 : 0 : 0 : 0 : 0",
        ] {
            assert_eq!(parse_to_line(line).as_deref(), Some(line), "line: {line}");
        }
    }

    #[test]
    fn run_csharp_line_parse_matches_csharp_grammar() {
        // {#crlf#} -> CRLF; " :: " survives literally; round-trips via to_line.
        assert_eq!(
            parse_to_line("RUN CSHARP : var x = 1 + 1;"),
            Some("RUN CSHARP : var x = 1 + 1;".to_string())
        );
        assert_eq!(
            parse_to_line("RUN CSHARP : line1{#crlf#}line2 :: kept"),
            Some("RUN CSHARP : line1{#crlf#}line2 :: kept".to_string())
        );
        // Code containing an unescaped " : " re-joins the tail
        // instead of truncating at it (the code is the only field).
        assert_eq!(
            parse_to_line("RUN CSHARP : a : b"),
            Some("RUN CSHARP : a : b".to_string())
        );
        // Not our keyword -> None.
        assert!(parse_to_line("DELAY : 5").is_none());
        // Bare name (the displayed row, which shows no detail
        // columns) loads with empty code instead of aborting
        // the whole macro load.
        let factories: Vec<Box<dyn CommandParser>> = vec![Box::new(MiscCommandParser)];
        assert!(crate::mcr::parse_command_string("RUN CSHARP", &factories).is_ok());
    }

    #[test]
    fn command_names_match_csharp() {
        assert_eq!(UrlCommand { url: String::new() }.command_name(), "OPEN URL");
        assert_eq!(
            RasCommand {
                connection_name: String::new()
            }
            .command_name(),
            "DIAL-UP/VPN"
        );
        assert_eq!(
            ShutdownCommand { shut_type: 3 }.describe(),
            vec!["SHUTDOWN".to_string(), "LogOff".to_string()]
        );
        assert_eq!(
            FindPixelCommand {
                color: 255,
                foreground_window_only: false,
                search_in_rect: false,
                rectangle_to_search_in: Rect::EMPTY,
            }
            .describe(),
            vec!["FIND PIXEL".to_string(), "0000FF".to_string()]
        );
    }

    #[test]
    fn parse_uint_accepts_dotnet_signed_zero() {
        // .NET `uint.Parse` (NumberStyles.Integer, AllowLeadingSign)
        // accepts "-0"/"-00" as 0 — Rust's u32 parse rejects '-'.
        assert_eq!(parse_uint("0").unwrap(), 0);
        assert_eq!(parse_uint("-0").unwrap(), 0);
        assert_eq!(parse_uint("+0").unwrap(), 0);
        assert_eq!(parse_uint(" -00 ").unwrap(), 0);
        assert_eq!(parse_uint("42").unwrap(), 42);
        // Nonzero negatives and junk stay parse errors.
        assert!(parse_uint("-1").is_err());
        assert!(parse_uint("-01").is_err());
        assert!(parse_uint("-").is_err());
        assert!(parse_uint("abc").is_err());
        // Signed zero however long the zero run; a long nonzero
        // run past u32::MAX is an overflow error, never a wrap.
        assert_eq!(parse_uint(&format!("-{}", "0".repeat(60))).unwrap(), 0);
        assert_eq!(parse_uint("4294967295").unwrap(), u32::MAX);
        assert!(parse_uint("4294967296").is_err());
        assert!(parse_uint(&"9".repeat(60)).is_err());
    }

    #[test]
    fn color_fields_accept_dialog_hex_spelling() {
        // The RGB dialog field and the command list both show the
        // colour as hex (`FF0000`, dialog also accepts `0xFF0000`),
        // but the file stores decimal — copying the displayed
        // spelling into a hand-edited .mcr aborted the whole load
        // (`uint.Parse` on `FF0000`). Unambiguous hex (a letter
        // digit, or the `0x` prefix) now loads as that colour and
        // re-saves in the canonical decimal form; an all-digit
        // field stays decimal, as every existing file means it.
        for (line, describe_hex, canonical) in [
            (
                "FIND PIXEL : FF0000 : 0",
                "FF0000",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "IF PIXEL COLOR EQUALS : 10 : 20 : 00ff00 : 0",
                "00FF00",
                "IF PIXEL COLOR EQUALS : 10 : 20 : 65280 : 0",
            ),
            (
                "IF PIXEL FOUND : 0x0000FF : 0",
                "0000FF",
                "IF PIXEL FOUND : 255 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            // Padding around the field, like the numeric fields.
            (
                "FIND PIXEL :  FF0000  : 0",
                "FF0000",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            // Decimal spellings are untouched, including an
            // all-digit field that could be read as hex.
            (
                "FIND PIXEL : 16711680 : 0",
                "FF0000",
                "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
            (
                "FIND PIXEL : 123456 : 0",
                "01E240",
                "FIND PIXEL : 123456 : 0 : 0 : 0 : 0 : 0 : 0",
            ),
        ] {
            let cmds = crate::mcr::parse_commands(line)
                .unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "line `{line}`");
            let cmd = cmds[0].lock().unwrap();
            assert_eq!(cmd.describe()[1], describe_hex, "line `{line}`");
            assert_eq!(cmd.to_line(), canonical, "line `{line}`");
        }
        // Past `0xRRGGBB` the dialog rejects the colour (an ARGB
        // `FFFFFFFF` could never equal a screen pixel); the file
        // keeps rejecting it instead of storing a dead colour.
        // `#` and signs are not dialog spellings either.
        for line in [
            "FIND PIXEL : FFFFFFFF : 0",
            "FIND PIXEL : 0x1000000 : 0",
            "FIND PIXEL : #FF0000 : 0",
            "FIND PIXEL : -FF0000 : 0",
            "FIND PIXEL : GG0000 : 0",
        ] {
            assert!(
                crate::mcr::parse_commands(line).is_err(),
                "line `{line}` must stay a parse error"
            );
        }
    }

    #[test]
    fn parse_int_uint_use_dotnet_integer_grammar() {
        // Regression: these used Rust `trim()` + `parse::<i32>()`,
        // which accepts Unicode-whitespace padding .NET
        // `int.Parse` rejects (IsWhite is space + \t..=\r only)
        // and rejects the trailing NULs .NET's TrailingZeros
        // compat accepts — so a hand-edited .mcr field padded
        // with NBSP loaded here but failed in the original, and
        // a NUL-terminated field silently dropped its command
        // here while loading fine there. Same grammar as the
        // clipboard `parse_integer` path.
        assert_eq!(parse_int(" 5 ").unwrap(), 5);
        assert_eq!(parse_int("\t-42\r\n").unwrap(), -42);
        assert_eq!(parse_int("-0").unwrap(), 0);
        assert_eq!(parse_int("5\0\0").unwrap(), 5);
        assert_eq!(parse_int("5 \0").unwrap(), 5);
        assert!(parse_int("\u{A0}5\u{A0}").is_err());
        assert!(parse_int("\u{2003}5").is_err());
        assert!(parse_int("5\0 ").is_err());
        assert_eq!(parse_uint("5\0").unwrap(), 5);
        assert!(parse_uint("\u{A0}5").is_err());
        // >50-digit fields judge by value: long zero runs parse,
        // long nonzero runs overflow as errors (not panics, not
        // silent truncation to 0).
        assert_eq!(parse_int(&format!("{}41", "0".repeat(60))).unwrap(), 41);
        assert!(parse_int(&"9".repeat(60)).is_err());
        assert!(parse_int(&format!("-{}", "9".repeat(60))).is_err());
        // Double spellings in an integer field are parse errors,
        // never a silent 0.
        for bad in ["NaN", "Infinity", "-Infinity", "1e999", "1e-999", "1.5"] {
            assert!(parse_int(bad).is_err(), "input {bad:?}");
            assert!(parse_uint(bad).is_err(), "input {bad:?}");
        }
    }
}
