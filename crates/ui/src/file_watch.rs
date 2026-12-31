//! `.mcr` file watcher — `InitFileSystemWatcher`
//!.
//!
//! - Armed by `LoadFile(insert: false)` and `SaveAS`/`SaveFile` — i.e.
//!   only for a real on-disk path; "Untitled" never arms it, and `New`
//!   deliberately does NOT disarm (the specified watcher keeps pointing at the
//!   last real file, so its prompt can still fire afterwards).
//! - `Changed` events queue a reload prompt; the shell tick drains the
//!   queue and shows `"The macro was changed by another program.
//!   Reload?"` (title `"Reload"`, Yes/No) — with an added warning
//!   that unsaved changes will be discarded when the open document
//!   is dirty and backed by a current file
//!   ([`reload_prompt_message`]); No keeps the document. Yes reloads
//!   the *current*
//!   file (`LoadFile(_strCurrentFile)`) — after `New` that is
//!   `"Untitled"`, which `File.Exists` rejects, so the reload silently
//!   no-ops while the prompt still appeared.
//! - C# sets `EnableRaisingEvents = false` around the `SaveFile` write;
//!   this implementation mirrors that with two mechanisms:
//!   [`FileWatch::begin_self_write`] sets a `writing` flag for the
//!   duration of the write (events in flight are dropped, like FSW
//!   events raised while events are disabled) and records the exact
//!   bytes being written. The post-write echo — which `notify` can
//!   deliver after the write returns — is recognised because the file
//!   still holds precisely those bytes. An external write landing
//!   between our write and its echo changes the content, so its event
//!   always fires; timestamp collisions cannot suppress it.
//! - The `writing` window's edges are ordered so dropped events
//!   are always covered: the pre-write snapshot is taken before
//!   the window opens (an external write during canonicalisation
//!   or the snapshot read queues its event or differs from the
//!   snapshot, never absorbed into it), and the window closes
//!   before the end-of-write recheck (a write landing after that
//!   recheck read the disk queues its event normally instead of
//!   being dropped with the recheck already passed).
//! - Queued prompts coalesce per file, across the spellings the
//!   different notices carry (one external save routinely
//!   raises several `Changed` events; prompting once per event repeats
//!   the identical modal, including after a Yes reload), and a
//!   successful load/save of the watched file clears queued prompts
//!   while the file still holds exactly the loaded/saved content —
//!   the tick can be blocked by a native dialog while an event
//!   queues, and by the time it drains the user may
//!   already have reloaded or saved over that change, so the prompt
//!   would be stale (Yes would reload the just-saved content over
//!   edits made since).
//! - A backend rescan notice (inotify queue overflow, FSEvents
//!   MUST_SCAN_SUBDIRS) means events were dropped and an external
//!   change may have been among them; it queues the same reload
//!   prompt for the watched file instead of being filtered out with
//!   the other non-`Modify` kinds. A rescan carries no evidence the
//!   watched file itself changed (the overflow can come from sibling
//!   files), so it is suppressed whenever the file still holds
//!   exactly the last known (loaded/saved/declined) bytes, however
//!   long ago they were noted — otherwise rescan churn in a busy
//!   directory re-prompts for unchanged content every time the
//!   self-write TTL lapses, including right after the user answered
//!   the previous prompt. A real `Changed` event for byte-identical
//!   content still prompts once the TTL lapses, as before.
//! - A macro opened through a symlink (final component or
//!   parent) is watched under both spellings: the canonical
//!   target and the as-opened alias, whose parent directory is
//!   watched too. Retargeting the link changes what the open
//!   path names without touching the target, so watching only
//!   the target never prompted and the next save silently
//!   overwrote the newly named file, which was never loaded.
//!   Delete + recreate of the watched file queues the same
//!   prompt (`Create`), since hard-link recreation and
//!   unlink + symlink retargeting raise no `Modify` event.
//!   The opened spelling is the stable identity across a
//!   retarget: declining that prompt acknowledges the new
//!   target's bytes and re-arms the watch onto it (edits there
//!   prompt again), a re-arm onto the new target inherits the
//!   known content like a same-file re-arm, and the dirty-Save
//!   comparison still runs against the last known bytes —
//!   keying any of those on the canonical target alone dropped
//!   the decline, stranded the watch on the old target, and
//!   let a dirty Save write through the link over a version
//!   nobody had acknowledged.
//! - Renaming/deleting the watched file's parent directory strands
//!   the OS watch on the old inode; the parent-gone event marks the
//!   watcher dead (and `sync_file_watch` also compares the parent
//!   directory identity), so the next Open/Save re-arms onto a
//!   recreated directory instead of silently never prompting again.
//!   A same-file re-arm inherits the old watcher's queued prompts
//!   and known content ([`FileWatch::inherit_state_from`]): dropping
//!   them lost a deferred prompt and left the next dirty Save with
//!   nothing to compare against, overwriting an external version
//!   that landed while the old watch was stranded.
//! - Content the user has already incorporated (reload) or declined
//!   is noted like a self-write, so a late duplicate event for that
//!   same change does not prompt a second time.
//! - An external overwrite landing inside the self-write window
//!   (after our rename, before the window closes) has its event
//!   dropped with the rest of the window, so
//!   [`FileWatch::end_self_write`] rechecks the disk and queues
//!   the prompt itself: after a successful write, anything but
//!   exactly the written bytes (including a revert to the exact
//!   pre-write bytes, which is not a failed save); after a failed
//!   write, anything matching neither the pre-write snapshot nor
//!   the written bytes (a rename that landed before the error).
//! - An external write landing BEFORE our rename — while the
//!   replacement is still being staged in its tmp sibling — is
//!   caught by [`write_file_guarded`]: it rechecks the disk
//!   against the snapshot [`FileWatch::begin_self_write`] took
//!   immediately before the rename commits, and aborts the save
//!   (document stays dirty, external bytes stay on disk) instead
//!   of renaming over a change nobody saw; the end-of-write
//!   recheck then queues the usual reload prompt. The in-place
//!   fallback shapes (hard-linked / other-owned / read-only
//!   directory / rename denied) have no rename commit to
//!   recheck before, so they overwrite in verified chunks:
//!   each chunk's range must still hold the snapshot bytes
//!   before it is replaced, and an external write landing
//!   mid-save aborts at the next chunk instead of being
//!   overwritten unseen. The remaining races are the
//!   recheck-to-rename gap itself, an external change confined
//!   to the single chunk being written, and snapshot-less
//!   (unreadable / over-cap) files, whose delegated write can
//!   only be post-checked for identity and content.
//! - Canonicalisation is bounded and cached ([`canon`]): the
//!   gratuitous callers — every notify event for a sibling file,
//!   answering No after the share died while the prompt was up —
//!   must not park the notify or UI thread inside `canonicalize`
//!   for a dead share's filesystem timeout. A timed-out spelling
//!   falls back to its lexical absolute form and is skipped for a
//!   few minutes; the next open/save after the skip expires
//!   re-probes and re-arms on the canonical path, so the fallback
//!   never strands the watch permanently.
//! - A dirty Save of the current file first compares the disk
//!   against the last known (loaded/saved/declined) bytes
//!   ([`FileWatch::unacknowledged_disk_change`]): the guarded
//!   writer only rechecks against a snapshot taken at save start,
//!   so an external change whose reload prompt is still deferred
//!   (modal/transport) or whose event was missed would otherwise
//!   be overwritten unseen and its queued prompt cleared as
//!   stale. The first such Save refuses — document stays dirty,
//!   external bytes stay, the reload prompt is (re)queued — and
//!   notes the external bytes as known, so saving again after
//!   the refusal (or declining the prompt) deliberately
//!   overwrites. A picker-confirmed Save-As bypasses this: its
//!   confirm-time snapshot already guards that overwrite.
//! - The shell tick defers the reload prompt while a modal dialog,
//!   the Welcome dialog, or playback/recording is live
//!   ([`should_prompt_file_watch`]): answering Yes mid-dialog would
//!   reload the document under the open edit dialog (orphaning its
//!   pending state), and mid-transport it would swap the recorder
//!   collection under the running macro. The prompt stays queued
//!   and fires once the blocker clears.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use notify::event::{ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecursiveMode, Watcher};

/// Lexical absolute spelling of `path` — `absolute` only prepends
/// the cwd (no `.`/`..`/symlink resolution, no filesystem probe
/// beyond the cwd lookup), so it never blocks on a dead share.
/// This is the fallback identity when canonicalisation times out.
fn lexical(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The synchronous canonicalisation [`canon`] bounds: resolve
/// `path` itself, else (first Save-As, file not created yet)
/// canonicalize the PARENT — which does exist — and re-append the
/// file name, so the self-write key still matches the resolved
/// path `notify` will report for the echo. `path` is already
/// lexical-absolute.
fn canon_uncached(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            match std::fs::canonicalize(parent) {
                Ok(cp) => cp.join(name),
                Err(_) => path.to_path_buf(),
            }
        }
        _ => path.to_path_buf(),
    }
}

/// Total time one [`canon`] probe may spend canonicalising before
/// falling back to the lexical spelling. Local canonicalisation
/// is sub-millisecond and a healthy LAN share answers in a few
/// round trips, so this never bites in normal use; it exists for
/// the spelling on a dead network share, where a synchronous
/// `canonicalize` blocks for the filesystem's own timeout — tens
/// of seconds on SMB, potentially unbounded on a hard-mounted
/// NFS export. The open/save callers sit next to inherent IO to
/// the same path, but the notify callback (per sibling event)
/// and the declined-prompt path (share may have died while the
/// prompt was up) have no such excuse to hang.
const CANON_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a successful [`canon`] result is reused for the same
/// spelling. One open/save/decline operation canonicalises the
/// same spelling several times (sync, begin-self-write, the
/// post-save comparison, note-known) and a burst of notify events
/// canonicalises the same parent per event; the cache collapses
/// those to one probe. It is deliberately short: a symlink
/// retargeted between operations is re-probed on the next one,
/// so the watch never keeps pointing at the old target.
const CANON_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a spelling whose canonicalisation timed out is
/// skipped (lexical fallback without probing) before it is tried
/// again. Without this, every notify event / save would pay the
/// full budget again while the share stays dead, and each attempt
/// would leave another worker thread parked inside the
/// filesystem call. With it, at most one parked worker per
/// distinct dead spelling per TTL window; once it expires the
/// next open/save re-probes, and a now-canonical result that
/// differs from a lexical-fallback `watched_path` re-arms the
/// watch on the canonical path.
const CANON_SKIP_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Process-wide [`canon`] cache + timed-out registry, keyed by
/// lexical absolute spelling. Process-wide because the UI thread
/// (open/save/decline) and the notify backend thread share it.
#[derive(Default)]
struct CanonState {
    cache: HashMap<PathBuf, (PathBuf, std::time::Instant)>,
    skip: HashMap<PathBuf, std::time::Instant>,
    /// Canonical path -> most recent differently-spelled path
    /// that resolved to it (opened through a symlink). The
    /// open/save caller canonicalises before arming, so by the
    /// time [`FileWatch::watch`] sees the canonical path the
    /// as-opened spelling is otherwise lost; this registry lets
    /// the watcher also watch that spelling's parent and catch
    /// the link being retargeted. Short-lived like the cache:
    /// only a spelling canonicalised moments ago (the same
    /// open/save operation) is adopted.
    aliases: HashMap<PathBuf, (PathBuf, std::time::Instant)>,
}

static CANON_STATE: Mutex<Option<CanonState>> = Mutex::new(None);

/// Canonicalize so watcher event paths, `begin_self_write` keys and the
/// `watched_path` comparison all agree — macOS `/tmp`, `/var` are
/// symlinks and `notify` reports resolved paths. Bounded and
/// cached per the constants above: on timeout the lexical
/// absolute spelling is the identity instead. That fallback is
/// still watchable (the OS resolves the parent when arming) and
/// still matches event paths reported in the as-watched spelling
/// ([`event_path_matches`]); only a backend that reports a
/// differently-resolved spelling (FSEvents through a symlinked
/// parent) can miss prompts until the skip expires and the next
/// open/save re-arms canonically — degraded, never permanent,
/// and only while the share is too slow to canonicalise at all.
/// `pub(crate)` so `AppState::sync_file_watch` resolves candidate paths
/// with the exact same rules before comparing against `watched_path`.
pub(crate) fn canon(path: &Path) -> PathBuf {
    canon_with(
        path,
        &CANON_STATE,
        CANON_BUDGET,
        CANON_CACHE_TTL,
        CANON_SKIP_TTL,
        std::time::Instant::now(),
        |p| canon_uncached(&p),
    )
}

/// [`canon`] with the state, budget/TTLs, clock and probe injected,
/// so the slow-filesystem behaviour is testable without a real
/// dead share. The probe runs on ONE detached worker thread per
/// uncached, unskipped spelling (never joined: a hung share parks
/// at most that thread per skip-TTL window); a zero budget or a
/// failed spawn falls back lexically without probing.
fn canon_with<F>(
    path: &Path,
    state: &Mutex<Option<CanonState>>,
    budget: std::time::Duration,
    cache_ttl: std::time::Duration,
    skip_ttl: std::time::Duration,
    now: std::time::Instant,
    probe: F,
) -> PathBuf
where
    F: FnOnce(PathBuf) -> PathBuf + Send + 'static,
{
    // Absolutize FIRST: `notify` reports absolute paths, so a bare
    // relative input must not slip through as a relative key —
    // self-write suppression lookups and the `watched_path`
    // comparison would silently miss.
    let spelling = lexical(path);
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let st = guard.get_or_insert_with(CanonState::default);
        st.cache
            .retain(|_, (_, at)| now.duration_since(*at) < cache_ttl);
        st.skip.retain(|_, retry_at| *retry_at > now);
        st.aliases
            .retain(|_, (_, at)| now.duration_since(*at) < cache_ttl);
        if let Some((resolved, _)) = st.cache.get(&spelling) {
            let resolved = resolved.clone();
            if spelling != resolved {
                if st.aliases.len() > 128 {
                    st.aliases.clear();
                }
                st.aliases.insert(resolved.clone(), (spelling, now));
            }
            return resolved;
        }
        if st.skip.contains_key(&spelling) || budget.is_zero() {
            return spelling;
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
    let probe_spelling = spelling.clone();
    let spawned = std::thread::Builder::new()
        .name("file-watch-canon".to_string())
        .spawn(move || {
            let _ = tx.send(probe(probe_spelling));
        });
    if spawned.is_err() {
        return spelling;
    }
    match rx.recv_timeout(budget) {
        Ok(resolved) => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let st = guard.get_or_insert_with(CanonState::default);
            // Bound the cache: spellings are few (one watched file
            // plus its parents/aliases), so a flood means churn —
            // drop it rather than grow without limit.
            if st.cache.len() > 128 {
                st.cache.clear();
            }
            st.skip.remove(&spelling);
            // Cache the identity too: the declined-prompt path
            // canonicalises the already-canonical queued spelling,
            // and that must not re-probe a share that died while
            // the prompt was up.
            st.cache.insert(resolved.clone(), (resolved.clone(), now));
            if spelling != resolved {
                if st.aliases.len() > 128 {
                    st.aliases.clear();
                }
                st.aliases.insert(resolved.clone(), (spelling.clone(), now));
            }
            st.cache.insert(spelling, (resolved.clone(), now));
            resolved
        }
        Err(_) => {
            // Timeout (or a panicking probe): only this spelling
            // is known-slow — record just it and fall back
            // lexically. The detached worker exits whenever the
            // filesystem call eventually returns.
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get_or_insert_with(CanonState::default)
                .skip
                .insert(spelling.clone(), now + skip_ttl);
            spelling
        }
    }
}

/// How long a self-write suppression entry stays valid — echoes arrive
/// within milliseconds; anything older is treated as external.
const SELF_WRITE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Test seam: drop `path`'s cached canonicalisation so the next
/// [`canon`] re-probes, as it would once `CANON_CACHE_TTL` lapses
/// between operations (a prompt answered, or a save made, minutes
/// after the open that cached the spelling).
#[cfg(test)]
pub(crate) fn forget_canon_cache_for_test(path: &Path) {
    let spelling = lexical(path);
    let mut guard = CANON_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(st) = guard.as_mut() {
        st.cache.remove(&spelling);
    }
}

/// Owns the `notify` watcher plus the queues shared with the UI thread.
pub struct FileWatch {
    /// Keeps the OS watch alive; events flow through `pending`.
    _watcher: notify::RecommendedWatcher,
    /// Paths with unhandled `Changed` events, coalesced per path.
    pending: Arc<Mutex<Vec<PathBuf>>>,
    /// Canonical path -> (bytes of our last write, write time); a
    /// `Changed` event is our own echo while the file still holds
    /// exactly those bytes. Entries expire — an external program that
    /// later writes byte-identical content must still prompt (C# would).
    self_writes: Arc<Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>>>,
    /// `EnableRaisingEvents = false` window — true while our write runs.
    writing: Arc<AtomicBool>,
    /// `(canonical path, lexical spelling, disk snapshot before
    /// the write)` captured by [`FileWatch::begin_self_write`]:
    /// [`write_file_guarded`] rechecks against it immediately
    /// before its rename commits, and at
    /// [`FileWatch::end_self_write`] a failed write whose disk no
    /// longer matches it (nor the written bytes) means an
    /// external overwrite landed inside the window and its event
    /// was dropped. The lexical spelling is the second
    /// `self_writes` key, restored with the canonical one when a
    /// failed write leaves the before-state on disk.
    write_snapshot: Mutex<Option<(PathBuf, PathBuf, DiskSnapshot)>>,
    /// Set when the notify backend reports an error (inotify watch
    /// limit/queue overflow, watched directory removed, …): the OS
    /// watch is gone or unreliable, so the next `sync_file_watch`
    /// (Open/Save) must re-arm instead of keeping this watcher just
    /// because it points at the same path.
    dead: Arc<AtomicBool>,
    /// The file currently being watched (for tests/diagnostics).
    watched: PathBuf,
    /// The as-opened spelling when it differs from the canonical
    /// `watched` (opened through a symlinked final component or
    /// parent): its parent is watched too, so retargeting that
    /// link — which changes what the open path names without
    /// touching the canonical target — still queues the prompt
    /// instead of letting the next save silently overwrite the
    /// newly named file, which was never loaded.
    alias: Option<PathBuf>,
    /// `(dev, ino)` of the parent directory at arm time. The OS
    /// watch follows the directory inode, so if the parent is
    /// renamed/deleted and recreated at the same path, the watch is
    /// stranded on the old inode and events in the new directory
    /// are never delivered — identity mismatch marks it stale.
    #[cfg(unix)]
    parent_id: Option<(u64, u64)>,
    /// Same stale-watch identity for the alias parent.
    #[cfg(unix)]
    alias_parent_id: Option<(u64, u64)>,
}

/// `(dev, ino)` identity of a directory, for stale-watch detection.
#[cfg(unix)]
fn dir_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|md| (md.dev(), md.ino()))
}

/// Read the watched macro's current bytes for a content comparison
/// or snapshot, bounded exactly like the macro loader: only a
/// regular file (symlinks to one included) of at most `cap` bytes
/// is read, anything else — a FIFO/device/socket the watched path
/// was swapped for, a file grown past the cap, a missing/unreadable
/// file — yields `None` without opening it. The plain `fs::read`
/// this replaces would block the notify/UI thread forever on a
/// writer-less FIFO, stream a device such as `/dev/zero` without
/// end, or pull a multi-GB replacement into RAM, even though the
/// load path itself rejects all of those. Callers comparing against
/// known content pass that content's length as `cap`, so a larger
/// replacement is `None` (not equal) from its metadata alone.
/// On Windows the metadata probe cannot tell a named pipe or
/// character device from a regular file (`std` calls both
/// `is_file()`, and both report a length within any cap), so
/// the opened handle is judged by `GetFileType` before any
/// byte is read — disk only, the GUI macro loader's rule, as
/// a snapshot/comparison read has no piped-macro allowance.
/// Opening a pipe/device itself does not park (a busy pipe
/// fails the open), so the post-open judge is in time. On
/// unix the open itself is non-blocking and the opened file
/// is judged regular and within the cap before any byte is
/// read, so a path swapped for a FIFO/device between the
/// metadata probe and the open cannot park the caller either;
/// the `take(cap + 1)` still bounds a file that grows after
/// that judge.
pub fn read_macro_bytes_bounded(path: &Path, cap: u64) -> Option<Vec<u8>> {
    read_macro_bytes_bounded_with_hook(path, cap, &mut || {})
}

/// [`read_macro_bytes_bounded`] with a seam invoked between the
/// metadata probe and the open, so a test can swap the path in
/// exactly that window.
fn read_macro_bytes_bounded_with_hook(
    path: &Path,
    cap: u64,
    before_open: &mut dyn FnMut(),
) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let md = std::fs::metadata(path).ok()?;
    if !md.is_file() || md.len() > cap {
        return None;
    }
    before_open();
    let file = open_file_nonblocking(path, false).ok()?;
    #[cfg(windows)]
    if !opened_file_is_regular_disk(&file) {
        return None;
    }
    // Judge the opened file, not just the probed path: the
    // path may have been swapped after the probe above.
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > cap {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= cap).then_some(bytes)
}

/// Open `path` for reading (or reading and writing) without
/// ever parking in the open itself: on unix `O_NONBLOCK`
/// makes opening a swapped-in FIFO/device return at once so
/// the caller can judge the opened file and refuse it, where
/// a plain blocking open of a writer-less FIFO would hang
/// the notify/UI thread forever. The flag is inert on the
/// regular files callers proceed with. On Windows opening a
/// pipe/device does not park, and callers judge the handle
/// with `GetFileType` instead.
fn open_file_nonblocking(path: &Path, read_write: bool) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    if read_write {
        opts.write(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    opts.open(path)
}

/// Win32 `FILE_TYPE_*` classification for the snapshot/
/// comparison reads: only a disk file is a regular macro.
/// `FILE_TYPE_PIPE` (3, a named pipe) and `FILE_TYPE_CHAR`
/// (2, `CON`/`COM1`/`NUL`/...) would park or stream the read;
/// `FILE_TYPE_UNKNOWN` (0) is also how `GetFileType` reports
/// failure, so it is not waved through. The `FILE_TYPE_REMOTE`
/// bit (0x8000) is masked off so a macro on a network share
/// still snapshots. Pure (raw `u32`, no Win32 types) so the
/// table is testable on any platform.
#[cfg(any(windows, test))]
fn windows_file_type_is_regular_disk(file_type: u32) -> bool {
    const FILE_TYPE_DISK: u32 = 0x0001;
    const FILE_TYPE_REMOTE: u32 = 0x8000;
    file_type & !FILE_TYPE_REMOTE == FILE_TYPE_DISK
}

/// [`windows_file_type_is_regular_disk`] on an opened file's
/// handle.
#[cfg(windows)]
fn opened_file_is_regular_disk(file: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    // SAFETY: `file` owns a live handle for the call's
    // duration; `GetFileType` only queries it.
    let file_type = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetFileType(
            file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
        )
    };
    windows_file_type_is_regular_disk(file_type)
}

/// [`read_macro_bytes_bounded`] at the engine macro cap — for
/// snapshots with no known content to compare against.
pub fn read_macro_bytes_capped(path: &Path) -> Option<Vec<u8>> {
    read_macro_bytes_bounded(path, openrecorder_engine::mcr::MAX_MACRO_FILE_BYTES)
}

/// (Device, inode) identity of a file, for the in-place
/// writers that must land on the very file a snapshot
/// described rather than a replacement at the same path.
#[cfg(unix)]
fn metadata_identity(md: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (md.dev(), md.ino())
}

/// Permission/ownership shape of the file a save is about to
/// replace. Compared at the pre-rename recheck alongside the
/// bytes: an external chmod/chown/new-hard-link during the save
/// window would otherwise be silently reverted by the rename
/// (which carries the permissions captured when the tmp was
/// staged, and breaks a hard link created after staging began).
#[derive(Clone, PartialEq)]
struct ModeFingerprint {
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    nlink: u64,
    #[cfg(not(unix))]
    readonly: bool,
}

fn mode_fingerprint(md: &std::fs::Metadata) -> ModeFingerprint {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ModeFingerprint {
            mode: md.permissions().mode() & 0o7777,
            uid: md.uid(),
            nlink: md.nlink(),
        }
    }
    #[cfg(not(unix))]
    {
        ModeFingerprint {
            readonly: md.permissions().readonly(),
        }
    }
}

/// Identity of a present file whose bytes could not be snapshot
/// (unreadable, past the macro cap, or not a regular file): the
/// recheck can only compare this fingerprint, so an external
/// rewrite preserving length, mtime and inode slips through —
/// the bounded-read residual, confined to files whose content
/// the loader itself would refuse or cannot read.
#[derive(Clone, PartialEq)]
struct PresentFingerprint {
    len: u64,
    modified: Option<std::time::SystemTime>,
    is_file: bool,
    mode: ModeFingerprint,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn present_fingerprint(md: &std::fs::Metadata) -> PresentFingerprint {
    PresentFingerprint {
        len: md.len(),
        modified: md.modified().ok(),
        is_file: md.is_file(),
        mode: mode_fingerprint(md),
        #[cfg(unix)]
        dev: {
            use std::os::unix::fs::MetadataExt;
            md.dev()
        },
        #[cfg(unix)]
        ino: {
            use std::os::unix::fs::MetadataExt;
            md.ino()
        },
    }
}

#[derive(Clone)]
enum DiskState {
    /// No file at the effective path (a first Save-As, or the
    /// file was deleted before the save began): creating it is
    /// the save's job, but a file APPEARING during the window is
    /// an external write the rename must not clobber unseen.
    Missing,
    /// Exact bytes (bounded read) plus the mode shape. The
    /// identity is not part of the pre-rename recheck (a
    /// replacement holding identical bytes and mode loses
    /// nothing to the rename); the in-place writers use it to
    /// insist they land on the very file that was snapshot.
    Bytes {
        bytes: Vec<u8>,
        mode: ModeFingerprint,
        #[cfg(unix)]
        identity: (u64, u64),
    },
    /// Present but bytes unavailable — see [`PresentFingerprint`].
    Present(PresentFingerprint),
    /// The path could not even be probed (symlink loop, dead
    /// share): the guarded writer's own resolve/probe produces
    /// the real error, and the recheck only insists the state is
    /// still unprobeable rather than inventing a change.
    Unknown,
}

struct DiskSnapshotInner {
    /// Symlink-resolved path the write will land on; a retarget
    /// during the window changes this and aborts the save.
    effective: PathBuf,
    state: DiskState,
}

/// What was on disk when a save began — the before-state
/// [`write_file_guarded`] rechecks immediately before renaming
/// and [`FileWatch::end_self_write`] rechecks after a failed
/// write. Cheap to clone (the bytes sit behind an `Arc`) so
/// `begin_self_write` can hand one copy to the writer and keep
/// one for the end-of-write recheck without duplicating a
/// potentially cap-sized snapshot.
#[derive(Clone)]
pub(crate) struct DiskSnapshot {
    inner: Arc<DiskSnapshotInner>,
}

/// Snapshot the disk state at `path` (following symlinks to the
/// effective target, like the writer does). Never blocks on a
/// non-regular file and never reads past the macro cap — see
/// [`read_macro_bytes_bounded`]. A file being written by another
/// program at snapshot time can yield a torn byte snapshot; the
/// recheck then sees the completed external content differ and
/// aborts, which is the safe direction.
pub(crate) fn capture_disk_snapshot(path: &Path) -> DiskSnapshot {
    let (effective, state) = match openrecorder_engine::resolve_symlink_target(path) {
        Err(_) => (path.to_path_buf(), DiskState::Unknown),
        Ok(effective) => {
            let state = match std::fs::metadata(&effective) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => DiskState::Missing,
                Err(_) => DiskState::Unknown,
                Ok(md) => {
                    let bytes = if md.is_file()
                        && md.len() <= openrecorder_engine::mcr::MAX_MACRO_FILE_BYTES
                    {
                        read_macro_bytes_bounded(
                            &effective,
                            openrecorder_engine::mcr::MAX_MACRO_FILE_BYTES,
                        )
                    } else {
                        None
                    };
                    match bytes {
                        Some(bytes) => DiskState::Bytes {
                            bytes,
                            mode: mode_fingerprint(&md),
                            #[cfg(unix)]
                            identity: metadata_identity(&md),
                        },
                        None => DiskState::Present(present_fingerprint(&md)),
                    }
                }
            };
            (effective, state)
        }
    };
    DiskSnapshot {
        inner: Arc::new(DiskSnapshotInner { effective, state }),
    }
}

impl DiskSnapshot {
    /// Length of the snapshot bytes, 0 when there are none — for
    /// bounding the end-of-write recheck read.
    fn bytes_len(&self) -> u64 {
        match &self.inner.state {
            DiskState::Bytes { bytes, .. } => bytes.len() as u64,
            _ => 0,
        }
    }

    /// (Device, inode) of the snapshot file, when it was
    /// present and the platform exposes one.
    #[cfg(unix)]
    fn identity(&self) -> Option<(u64, u64)> {
        match &self.inner.state {
            DiskState::Bytes { identity, .. } => Some(*identity),
            DiskState::Present(fp) => Some((fp.dev, fp.ino)),
            DiskState::Missing | DiskState::Unknown => None,
        }
    }

    /// Whether the disk at `path` still holds exactly this
    /// snapshot: same symlink target, same bytes and mode shape
    /// (or same fingerprint / still missing / still unprobeable).
    /// A pure touch (mtime only, bytes and mode identical) still
    /// matches — overwriting it loses nothing. An xattr-only
    /// external change is not detected (the watcher filters
    /// metadata events the same way).
    pub(crate) fn matches_current(&self, path: &Path) -> bool {
        // A replacement that grew/shrank (or vanished) is a
        // mismatch from metadata alone — do not read a grown
        // file whole just to learn it differs.
        if let DiskState::Bytes { bytes, .. } = &self.inner.state {
            match std::fs::metadata(&self.inner.effective) {
                Ok(md) if md.is_file() && md.len() == bytes.len() as u64 => {}
                _ => return false,
            }
        }
        let now = capture_disk_snapshot(path);
        // Compare targets canonically: the snapshot may spell
        // the target through a symlinked parent while the
        // end-of-write recheck passes the canonical key (or the
        // reverse). A retarget to a different file still
        // differs; a retarget to the same file is no change.
        if canon(&now.inner.effective) != canon(&self.inner.effective) {
            return false;
        }
        match (&self.inner.state, &now.inner.state) {
            (DiskState::Missing, DiskState::Missing) => true,
            (
                DiskState::Bytes { bytes, mode, .. },
                DiskState::Bytes {
                    bytes: now_bytes,
                    mode: now_mode,
                    ..
                },
            ) => bytes == now_bytes && mode == now_mode,
            (DiskState::Present(fp), DiskState::Present(now_fp)) => fp == now_fp,
            (DiskState::Unknown, DiskState::Unknown) => true,
            _ => false,
        }
    }
}

/// The save-abort error for an external change caught by the
/// pre-rename recheck or during a verified in-place write.
/// The document stays dirty (the caller only clears dirty on
/// `Ok`), so saving again deliberately overwrites, and the
/// queued reload prompt offers the other resolution. The path
/// renders through [`crate::file_drop::path_notice_line`]:
/// this message is shown verbatim in the Error dialog, so a
/// crafted name must not forge extra dialog lines or hand it
/// an unbounded body (the same rule the watcher log lines and
/// the in-place refusal errors below follow).
pub(crate) fn external_change_error(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        format!(
            "{} was changed by another program while saving. \
             Save again to overwrite it, or reload it first.",
            crate::file_drop::path_notice_line(path)
        ),
    )
}

/// Create the staged tmp sibling exclusively with `mode` (unix)
/// from the start, mirroring the engine writer: creating it
/// `0666 & umask` and chmod-ing afterwards would leave a window
/// where another local user could open the still-empty tmp and
/// keep that fd past the later chmod to a private mode.
fn create_tmp_exclusive(tmp: &Path, mode: u32) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(tmp)
}

/// Fsync the parent directory so the rename into it is durable
/// (best-effort: the rename already landed, so a sync failure
/// must not report the save as failed).
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        if let Ok(dir_file) = std::fs::File::open(dir) {
            let _ = dir_file.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Sweep a previous crash's orphan tmp for this destination,
/// at most once per destination per process (the engine
/// writer's rule): the staged tmp uses the same
/// `<name>.tmp.<pid>.<counter>.<nanos>` shape the sweep
/// recognises — or, for a near-limit destination name, the
/// engine's short `.omr-save.<name-hash>.tmp.…` staging base —
/// so orphans from either writer are reclaimed, as is a legacy
/// plain `.omr-save.tmp.…` orphan from before the short base
/// carried the destination hash.
fn sweep_orphan_tmp_for_once(path: &Path) {
    static SWEPT: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    {
        let mut swept = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        let swept = swept.get_or_insert_with(HashSet::new);
        if !swept.insert(path.to_path_buf()) {
            return;
        }
    }
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    openrecorder_engine::sweep_orphan_tmp_files_for(path, now_nanos);
}

/// Post-check for a save delegated to the engine writer (the
/// snapshot-less shapes: unreadable or over-cap existing file,
/// and the refusal shapes if the file's shape changed under
/// us). The engine commit cannot be rechecked mid-write, so
/// verify afterwards that the path still names the snapshot
/// file (an external rename-over landing after the
/// pre-delegation recheck but before the engine opened the
/// file would otherwise be overwritten unseen, with the
/// end-of-write recheck seeing exactly our bytes) and holds
/// exactly the written bytes where readable. A mismatch
/// reports the save as aborted — document stays dirty — even
/// though our bytes landed; saving again deliberately
/// overwrites. An external in-place write to the same inode
/// that the delegation fully overwrote remains undetectable
/// here; that residual is confined to files whose bytes
/// could not be snapshot.
fn verify_delegated_write(
    path: &Path,
    effective: &Path,
    bytes: &[u8],
    before: &DiskSnapshot,
) -> std::io::Result<()> {
    #[cfg(not(unix))]
    let _ = before;
    let md = std::fs::metadata(effective).map_err(|_| external_change_error(path))?;
    #[cfg(unix)]
    if let Some(identity) = before.identity() {
        if metadata_identity(&md) != identity {
            return Err(external_change_error(path));
        }
    }
    if !md.is_file() || md.len() != bytes.len() as u64 {
        return Err(external_change_error(path));
    }
    // Content where readable: a write-only destination cannot
    // be read back, and its identity + length above are the
    // only post-check available.
    if let Ok(mut file) = open_file_nonblocking(effective, false) {
        // Windows: the metadata above calls a pipe/device
        // `is_file()` with length 0, so an empty write's
        // post-check would park reading it — judge the handle
        // like `read_macro_bytes_bounded` does. On unix the
        // non-blocking open plus the opened-file judge cover
        // a FIFO/device swapped in after the metadata above.
        #[cfg(windows)]
        if !opened_file_is_regular_disk(&file) {
            return Err(external_change_error(path));
        }
        if !file.metadata().is_ok_and(|md| md.is_file()) {
            return Err(external_change_error(path));
        }
        use std::io::Read as _;
        let mut current = Vec::new();
        let read = std::io::Read::by_ref(&mut file)
            .take(bytes.len() as u64 + 1)
            .read_to_end(&mut current);
        if read.is_err() || current != bytes {
            return Err(external_change_error(path));
        }
    }
    Ok(())
}

/// Delegate to the engine writer, then [`verify_delegated_write`].
fn write_delegated(
    path: &Path,
    effective: &Path,
    bytes: &[u8],
    before: &DiskSnapshot,
) -> std::io::Result<()> {
    openrecorder_engine::write_file_atomic(path, bytes)?;
    verify_delegated_write(path, effective, bytes, before)
}

/// Verified in-place overwrite of a regular writable file
/// whose exact before-bytes are known — the commit shape for
/// hard-linked, other-owned, read-only-directory and
/// rename-denied saves, where no rename can make the commit
/// atomic. The engine writer's order is mirrored (growth tail
/// first, then the prefix, then the shrink truncation, syncing
/// between phases, rolling back to the before-bytes on a write
/// error) and inode/owner/mode are preserved by construction,
/// but the write proceeds in chunks with verification around
/// each one: before a chunk overwrites its range, that range
/// must still hold the before-bytes (and the file length must
/// be exactly the expected intermediate length); after
/// writing, the chunk is read back. An external write landing
/// mid-save therefore aborts the save at the next chunk —
/// document stays dirty, external bytes outside the chunk
/// already written stay on disk, and the end-of-write recheck
/// queues the reload prompt — instead of being overwritten
/// unseen while its notify event is dropped by the self-write
/// window. The residual race is an external change whose
/// differing bytes are confined to the single chunk being
/// written, landing between that chunk's verification and its
/// write completing; the final whole-file verification catches
/// anything persisting outside that window.
fn write_in_place_verified(
    path: &Path,
    effective: &Path,
    bytes: &[u8],
    before: &DiskSnapshot,
    hook: &mut dyn FnMut(GuardedWritePhase),
) -> std::io::Result<()> {
    let DiskState::Bytes {
        bytes: before_bytes,
        ..
    } = &before.inner.state
    else {
        // Caller routes snapshot-less shapes to the engine.
        return write_delegated(path, effective, bytes, before);
    };
    // Non-blocking on unix so a FIFO/device swapped in for
    // the snapshot file cannot park (or be written to) here;
    // the opened-file judge below refuses it before any
    // chunk is read or written.
    let mut file = open_file_nonblocking(effective, true)?;
    let md = file.metadata()?;
    // Windows: `is_file()` also holds for a pipe/device, so
    // judge the opened handle before any chunk is read from
    // or written to it (see `read_macro_bytes_bounded`).
    #[cfg(windows)]
    let opened_is_disk = opened_file_is_regular_disk(&file);
    #[cfg(not(windows))]
    let opened_is_disk = true;
    if !md.is_file() || !opened_is_disk {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "{} is not a regular file",
                crate::file_drop::path_notice_line(effective)
            ),
        ));
    }
    if md.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{} is read-only",
                crate::file_drop::path_notice_line(effective)
            ),
        ));
    }
    #[cfg(unix)]
    if let Some(identity) = before.identity() {
        if metadata_identity(&md) != identity {
            return Err(external_change_error(path));
        }
    }
    let old_len = before_bytes.len();
    let new_len = bytes.len();
    if md.len() != old_len as u64 {
        return Err(external_change_error(path));
    }
    // ~256 chunks, bounded: small macros still split into
    // several verified chunks, large ones keep the syscall
    // count (and the verification reads, ~3x the file size)
    // proportional.
    let chunk = (old_len.max(new_len) / 256).clamp(512, 64 * 1024);
    let mut buf = vec![0u8; chunk];
    let mut chunk_index = 0usize;

    // One verified chunk write at `start`: `expected` is what
    // the range must still hold (`None` for the growth tail,
    // where the length check is the guard), `content` what
    // replaces it.
    macro_rules! write_chunk {
        ($start:expr, $expected:expr, $content:expr, $expected_len:expr) => {{
            let start: usize = $start;
            let content: &[u8] = $content;
            if file.metadata()?.len() != $expected_len as u64 {
                return Err(external_change_error(path));
            }
            if let Some(expected) = $expected {
                use std::io::{Read as _, Seek as _};
                file.seek(std::io::SeekFrom::Start(start as u64))?;
                if file.read_exact(&mut buf[..content.len()]).is_err()
                    || buf[..content.len()] != *expected
                {
                    return Err(external_change_error(path));
                }
            }
            {
                use std::io::{Seek as _, Write as _};
                file.seek(std::io::SeekFrom::Start(start as u64))?;
                if let Err(e) = file.write_all(content) {
                    rollback_in_place(&mut file, before_bytes);
                    return Err(e);
                }
            }
            {
                use std::io::{Read as _, Seek as _};
                file.seek(std::io::SeekFrom::Start(start as u64))?;
                if file.read_exact(&mut buf[..content.len()]).is_err()
                    || buf[..content.len()] != *content
                {
                    return Err(external_change_error(path));
                }
            }
            hook(GuardedWritePhase::InPlaceChunk(chunk_index));
            chunk_index += 1;
        }};
    }

    // Growth tail first (the engine writer's order): a failure
    // here leaves the old prefix untouched.
    if new_len > old_len {
        let mut start = old_len;
        while start < new_len {
            let end = (start + chunk).min(new_len);
            write_chunk!(start, None::<&[u8]>, &bytes[start..end], start);
            start = end;
        }
        if let Err(e) = file.sync_all() {
            rollback_in_place(&mut file, before_bytes);
            return Err(e);
        }
    }
    // Prefix overwrite.
    let prefix_len = old_len.min(new_len);
    let intermediate_len = old_len.max(new_len);
    let mut start = 0;
    while start < prefix_len {
        let end = (start + chunk).min(prefix_len);
        write_chunk!(
            start,
            Some(&before_bytes[start..end]),
            &bytes[start..end],
            intermediate_len
        );
        start = end;
    }
    if let Err(e) = file.sync_all() {
        rollback_in_place(&mut file, before_bytes);
        return Err(e);
    }
    // Shrink: verify the tail about to be truncated away still
    // holds the before-bytes, so an external write confined to
    // it is not silently discarded by the truncation.
    if new_len < old_len {
        let mut start = new_len;
        while start < old_len {
            let end = (start + chunk).min(old_len);
            if file.metadata()?.len() != old_len as u64 {
                return Err(external_change_error(path));
            }
            use std::io::{Read as _, Seek as _};
            file.seek(std::io::SeekFrom::Start(start as u64))?;
            if file.read_exact(&mut buf[..end - start]).is_err()
                || buf[..end - start] != before_bytes[start..end]
            {
                return Err(external_change_error(path));
            }
            start = end;
        }
        if let Err(e) = file.set_len(new_len as u64).and_then(|()| file.sync_all()) {
            rollback_in_place(&mut file, before_bytes);
            return Err(e);
        }
    }
    // Final verification: exact length and bytes through the
    // open file, and the path still naming that same file (an
    // external rename-over during the write leaves our bytes
    // on the old inode and theirs at the path — the
    // end-of-write recheck would queue the prompt, but the
    // save must not report success over it).
    if file.metadata()?.len() != new_len as u64 {
        return Err(external_change_error(path));
    }
    {
        use std::io::{Read as _, Seek as _};
        file.seek(std::io::SeekFrom::Start(0))?;
        let mut start = 0;
        while start < new_len {
            let end = (start + chunk).min(new_len);
            if file.read_exact(&mut buf[..end - start]).is_err()
                || buf[..end - start] != bytes[start..end]
            {
                return Err(external_change_error(path));
            }
            start = end;
        }
    }
    #[cfg(unix)]
    {
        let path_md = std::fs::metadata(effective).map_err(|_| external_change_error(path))?;
        if metadata_identity(&path_md) != metadata_identity(&file.metadata()?) {
            return Err(external_change_error(path));
        }
    }
    #[cfg(not(unix))]
    if read_macro_bytes_bounded(effective, new_len as u64).is_none_or(|current| current != bytes) {
        return Err(external_change_error(path));
    }
    Ok(())
}

/// Best-effort restore of the before-bytes after a write error
/// mid-overwrite (the engine writer's rollback, with the
/// snapshot as the backup). Never used after an external
/// change is detected — restoring would overwrite it.
fn rollback_in_place(file: &mut std::fs::File, before_bytes: &[u8]) {
    use std::io::{Seek as _, Write as _};
    let _ = file.seek(std::io::SeekFrom::Start(0));
    let _ = file.write_all(before_bytes);
    let _ = file.set_len(before_bytes.len() as u64);
    let _ = file.sync_all();
}

/// Commit shape for a regular writable existing file whose
/// save cannot rename (hard-linked, other-owned, read-only
/// directory, rename denied): verified in-place when the
/// exact before-bytes are known, engine delegation with its
/// post-check when they are not (unreadable / over-cap).
fn write_in_place_or_delegated(
    path: &Path,
    effective: &Path,
    bytes: &[u8],
    before: &DiskSnapshot,
    hook: &mut dyn FnMut(GuardedWritePhase),
) -> std::io::Result<()> {
    if matches!(before.inner.state, DiskState::Bytes { .. }) {
        write_in_place_verified(path, effective, bytes, before, hook)
    } else {
        write_delegated(path, effective, bytes, before)
    }
}

/// Atomic save of `bytes` to `path`, guarded against an
/// external write landing while the replacement is staged:
/// the new content is written and synced in a tmp sibling
/// (existing permissions/xattrs carried over, symlink target
/// resolved, first save gets `0666 & umask` with owner
/// read/write restored under an extreme umask — the engine
/// writer's semantics), then the disk is rechecked against
/// `before` and only then renamed over. A mismatch removes
/// the tmp and aborts with [`external_change_error`], leaving
/// the external bytes (or the external deletion/creation)
/// exactly as found.
///
/// Shapes whose commit is not a rename keep the engine
/// writer's semantics after the same recheck: a non-regular
/// or read-only existing file is refused (delegated, with a
/// post-check if its shape changed under us), and a
/// hard-linked or other-owned file (other-owned is detected
/// by comparing the existing owner against the staged tmp's
/// owner, which is this process's effective uid) and the
/// read-only-directory / rename-denied fallbacks are written
/// in place — verified chunk by chunk against the snapshot
/// when its exact bytes are known
/// ([`write_in_place_verified`]), delegated to the engine
/// writer with an identity/content post-check when they are
/// not. A destination name too long to carry the tmp suffix
/// stages under the engine's short hashed tmp name in the same
/// directory instead of failing the save outright, so the
/// per-destination orphan sweep still recognises its orphans.
/// Residual races: the
/// staged path's recheck-to-rename
/// gap; an external change confined to the single in-place
/// chunk being written; and, for snapshot-less files, an
/// external in-place write the delegation fully overwrites.
pub(crate) fn write_file_guarded(
    path: &Path,
    bytes: &[u8],
    before: &DiskSnapshot,
) -> std::io::Result<()> {
    write_file_guarded_with_hook(path, bytes, before, &mut |_| {})
}

/// Points inside [`write_file_guarded`] where the test seam
/// fires, so tests can land an external write inside a specific
/// window deterministically instead of racing a real writer
/// thread.
#[derive(Clone, Copy, PartialEq)]
enum GuardedWritePhase {
    /// Tmp durable, immediately before the pre-rename recheck.
    BeforeRecheck,
    /// In-place chunk `n` (0-based, in write order) has been
    /// written and read back verified; the rest of the file
    /// still holds the before-state.
    InPlaceChunk(usize),
}

/// [`write_file_guarded`] with a seam invoked at each
/// [`GuardedWritePhase`].
fn write_file_guarded_with_hook(
    path: &Path,
    bytes: &[u8],
    before: &DiskSnapshot,
    hook: &mut dyn FnMut(GuardedWritePhase),
) -> std::io::Result<()> {
    // A name Windows would silently mangle — a reserved
    // device name (`CON.mcr`, `nul.txt`), an alternate data
    // stream (`foo:bar.mcr`), a trailing space or dot stripped
    // to a different name (`foo.mcr `, `foo.mcr.`) — is not
    // the spelled file there: refuse up front with the engine
    // writers' clear error, before the tmp staging below can
    // aim its sibling (same stem) at it. The resolved target
    // is checked too — a link spelling can hide the mangled
    // name. Off Windows these are ordinary names and the
    // guard is a no-op.
    openrecorder_engine::ensure_not_mangled_windows_write_path(path)?;
    let effective = openrecorder_engine::resolve_symlink_target(path)?;
    openrecorder_engine::ensure_not_mangled_windows_write_path(&effective)?;
    // The link was retargeted (or the snapshot is for another
    // file): writing would land somewhere the snapshot never
    // described. Abort like any other external change.
    if canon(&effective) != canon(&before.inner.effective) {
        return Err(external_change_error(path));
    }
    sweep_orphan_tmp_for_once(&effective);
    let existing = std::fs::metadata(&effective).ok();
    if let Some(md) = &existing {
        #[cfg(unix)]
        let hard_linked = {
            use std::os::unix::fs::MetadataExt;
            md.nlink() > 1
        };
        #[cfg(not(unix))]
        let hard_linked = false;
        if !md.is_file() || md.permissions().readonly() {
            // Refusal shapes: the engine writer errors without
            // touching the file, so an external write during
            // the refusal is left for the end-of-write recheck
            // to prompt on. If the shape changed under us and
            // the delegation unexpectedly lands, its post-check
            // still catches a replaced file.
            if !before.matches_current(path) {
                return Err(external_change_error(path));
            }
            return write_delegated(path, &effective, bytes, before);
        }
        if hard_linked {
            if !before.matches_current(path) {
                return Err(external_change_error(path));
            }
            return write_in_place_or_delegated(path, &effective, bytes, before, hook);
        }
    }
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp_suffix = format!(
        ".tmp.{}.{:x}.{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut tmp_os = effective.as_os_str().to_os_string();
    tmp_os.push(&tmp_suffix);
    let mut tmp = PathBuf::from(tmp_os);
    #[cfg(unix)]
    let tmp_mode = {
        use std::os::unix::fs::PermissionsExt;
        existing
            .as_ref()
            .map(|md| md.permissions().mode() & 0o7777)
            .unwrap_or(0o666)
    };
    #[cfg(not(unix))]
    let tmp_mode = 0o666;
    let mut file = match create_tmp_exclusive(&tmp, tmp_mode) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidFilename => {
            // The destination name itself is legal but leaves no
            // room for the tmp suffix under the component limit
            // (a near-255-byte macro name), so staging beside it
            // under its own name can never succeed and the macro
            // could not be saved at all. Stage under the engine
            // writer's short staging name in the same directory
            // instead — same rename commit, same recheck, and
            // the base carries a hash of the destination name
            // so the per-destination orphan sweep still
            // recognises (and only) this destination's orphans;
            // two near-limit destinations in one directory mint
            // different bases, and the pid/counter/nanos suffix
            // plus exclusive creation keep live staging files
            // from ever colliding. If the short name is refused
            // for permission (read-only directory, which the
            // name-length error masked), the in-place fallback
            // below still applies.
            tmp = effective
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(format!(
                    "{}{tmp_suffix}",
                    openrecorder_engine::short_staging_base_for(&effective)
                ));
            match create_tmp_exclusive(&tmp, tmp_mode) {
                Ok(file) => file,
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied && existing.is_some() =>
                {
                    if !before.matches_current(path) {
                        return Err(external_change_error(path));
                    }
                    return write_in_place_or_delegated(path, &effective, bytes, before, hook);
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && existing.is_some() => {
            // Read-only directory, writable existing file: the
            // in-place fallback, after the recheck so an
            // external change that already landed is not
            // overwritten by the fallback either.
            if !before.matches_current(path) {
                return Err(external_change_error(path));
            }
            return write_in_place_or_delegated(path, &effective, bytes, before, hook);
        }
        Err(e) => return Err(e),
    };
    // Other-owned existing file: the rename would swap in a
    // file we own, locking the owner out (and succeeding where
    // the file was not writable by us at all). Write in place
    // instead. The tmp we just created is owned by our
    // effective uid, which is the comparison the engine makes
    // against `geteuid()`.
    #[cfg(unix)]
    if let Some(md) = &existing {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().is_ok_and(|tmp_md| tmp_md.uid() != md.uid()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            if !before.matches_current(path) {
                return Err(external_change_error(path));
            }
            return write_in_place_or_delegated(path, &effective, bytes, before, hook);
        }
    }
    if let Some(md) = &existing {
        // Restore any permission bits umask stripped at creation
        // BEFORE content lands, and carry xattrs/ACL/ownership
        // over — the rename replaces the inode.
        let _ = std::fs::set_permissions(&tmp, md.permissions());
        openrecorder_engine::copy_file_attributes_best_effort(&effective, &tmp);
    } else {
        // First save: the tmp was created `0666 & umask`, so an
        // extreme umask (`0777`, or `0277` stripping owner
        // write) minted it `0000`/`0400` and the landed macro
        // was one its owner could not reopen or re-save.
        // Restore owner read/write through the open handle
        // before content lands, leaving the group/other bits
        // the umask allowed exactly as they are (the engine
        // writer's heal). Best-effort like the restore above.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(md) = file.metadata() {
                let mode = md.permissions().mode() & 0o7777;
                if mode & 0o600 != 0o600 {
                    let _ = file.set_permissions(std::fs::Permissions::from_mode(mode | 0o600));
                }
            }
        }
    }
    let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(md) = &existing {
        // Writing clears setuid/setgid bits the attribute copy
        // restored; re-apply the existing mode before the rename.
        let _ = std::fs::set_permissions(&tmp, md.permissions());
    }
    hook(GuardedWritePhase::BeforeRecheck);
    if !before.matches_current(path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(external_change_error(path));
    }
    match std::fs::rename(&tmp, &effective) {
        Ok(()) => {
            sync_parent_dir(&effective);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && existing.is_some() => {
            // Rename denied after staging (directory permission
            // changed mid-save, destination locked): the
            // in-place fallback, rechecked first so the fallback
            // does not overwrite an external change that landed
            // while staging.
            let _ = std::fs::remove_file(&tmp);
            if !before.matches_current(path) {
                return Err(external_change_error(path));
            }
            write_in_place_or_delegated(path, &effective, bytes, before, hook)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Whether a `Changed`/rescan notice for `path` is our own save echo:
/// a self-write entry exists and the file still holds exactly those
/// bytes. An external write — even one landing between our write and
/// this event — changes the bytes and therefore always prompts.
/// `respect_ttl` is set for real `Changed` events (an external
/// byte-identical rewrite long after our save must still prompt);
/// rescan notices pass `false`, since they carry no evidence the
/// watched file changed at all and byte-identical known content
/// leaves nothing to reload.
fn is_self_write_echo(
    path: &Path,
    candidate: &Path,
    self_writes: &Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>>,
    respect_ttl: bool,
) -> bool {
    let writes = self_writes.lock().unwrap_or_else(|e| e.into_inner());
    // `begin_self_write`/`note_known_content` store under both the
    // canonical key and the lexical spelling, and the caller
    // passes the parent-canonicalised candidate — so the common
    // spellings all hit without probing the filesystem. The
    // `canon` fallback (bounded + cached) covers a final-component
    // symlink spelling; it is skipped entirely when nothing is
    // stored, instead of canonicalising on every matching event.
    let stored = writes
        .get(path)
        .or_else(|| writes.get(candidate))
        .or_else(|| writes.get(&lexical(path)))
        .or_else(|| {
            if writes.is_empty() {
                None
            } else {
                writes.get(&canon(path))
            }
        })
        .filter(|(_, at)| !respect_ttl || at.elapsed() < SELF_WRITE_TTL);
    match stored {
        Some((bytes, _)) => read_macro_bytes_bounded(path, bytes.len() as u64)
            .is_some_and(|cur| cur == *bytes),
        None => false,
    }
}

/// Queue a reload prompt for `path`, coalescing duplicates: one
/// external save routinely raises several `Changed` events
/// (truncate + write + close), and the shell prompts once per queued
/// entry — queueing every event repeats the identical "Reload?"
/// modal, including after the user already answered Yes and
/// reloaded. A change landing while that prompt is up queues afresh
/// once the queue has drained.
fn queue_pending(pending: &Mutex<Vec<PathBuf>>, path: PathBuf) {
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    if pending.contains(&path) {
        return;
    }
    // The notices for one change do not all carry the same
    // spelling: a `Changed` event queues the parent-canonicalised
    // candidate (final component unresolved), a rescan the
    // watched spelling, and the end-of-write recheck the
    // canonical key — through a symlinked final component those
    // differ, and exact-match coalescing showed the identical
    // prompt twice. Compare canonical identities on an exact
    // miss with a prompt already queued; `canon` is bounded and
    // cached, and this path is only reached for a duplicate
    // notice, never per sibling event.
    if !pending.is_empty() {
        let key = canon(&path);
        let duplicate = pending.iter().any(|queued| {
            let queued_key = canon(queued);
            queued_key == key || {
                #[cfg(any(windows, target_os = "macos"))]
                {
                    queued_key.to_string_lossy().to_lowercase()
                        == key.to_string_lossy().to_lowercase()
                }
                #[cfg(not(any(windows, target_os = "macos")))]
                {
                    false
                }
            }
        });
        if duplicate {
            return;
        }
    }
    pending.push(path);
}

/// notify watcher body — extracted so `watch` can wrap it in
/// `catch_unwind` (the callback may run on FSEvents' C-callback
/// thread). Mirrors `MainForm.InitFileSystemWatcher` subscribing
/// ONLY `Changed`: Deleted produces no prompt, but Created of the
/// watched file (or its alias) does — see the `Create` arm below.
/// Within Modify,
/// FSW `Changed` covers data/size/timestamp writes; notify's
/// `Metadata` (chmod/attrib) kind has no FSW `Changed` counterpart —
/// an attribute touch must not prompt.
///
/// Rename-OVER the watched file DOES prompt (`Name(To)` on
/// inotify/Windows, `Name(Any)` on FSEvents, which cannot tell the
/// two sides apart): that is the atomic-save shape (`sed -i`, git
/// checkout, atomic-save editors — and this app's own
/// `write_file_atomic`), so filtering it out silently missed every
/// external atomic save and a later Save overwrote it with the stale
/// document. Our own atomic save stays suppressed by the
/// content-keyed self-write entry below. Renaming the file AWAY
/// (`Name(From)`, plus inotify's `Name(Both)` companion whose `To`
/// twin already queued) must not prompt; on macOS a rename-away
/// also arrives as `Name(Any)` and prompts once, with Yes reloading
/// a now-missing file as a silent no-op.
#[allow(clippy::too_many_arguments)]
fn notify_cb(
    res: notify::Result<notify::Event>,
    watched: &Path,
    alias: Option<&Path>,
    pending: &Mutex<Vec<PathBuf>>,
    self_writes: &Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>>,
    writing: &AtomicBool,
    dead: &AtomicBool,
) {
    let event = match res {
        Ok(event) => event,
        Err(e) => {
            // Backend failure (inotify limit/queue overflow, watched
            // directory removed): mark dead so the next Open/Save
            // re-arms, and say so once instead of silently never
            // prompting again.
            if !dead.swap(true, Ordering::SeqCst) {
                openrecorder_engine::err_line!(
                    "openrecorder: file watcher error ({e}); \
                     external-change prompts paused until the next open/save"
                );
            }
            return;
        }
    };
    // Parent directory renamed away or deleted (inotify
    // `MOVE_SELF`/`DELETE_SELF` on the watched directory, mapped to
    // `Modify(Name(From))` / `Remove(Folder)` with the parent path):
    // the OS watch now follows the old inode, so a directory
    // recreated at the same path would never be watched and
    // external changes there would stop prompting silently. Mark
    // dead so the next Open/Save re-arms — checked before the
    // self-write window so the notice is not dropped with it.
    // Renaming/deleting the watched FILE itself does not strand
    // the directory watch and must not mark dead.
    if matches!(
        event.kind,
        EventKind::Remove(RemoveKind::Folder)
            | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    ) {
        // Either parent stranding (canonical or alias) kills the
        // watch the same way: events under the recreated
        // directory would never arrive.
        for parent in [Some(watched), alias]
            .into_iter()
            .flatten()
            .filter_map(|p| p.parent())
        {
            if event
                .paths
                .iter()
                .any(|p| p == parent || event_path_matches(p, parent))
                && !dead.swap(true, Ordering::SeqCst)
            {
                openrecorder_engine::err_line!(
                    "openrecorder: watched directory {} was moved or removed; \
                     external-change prompts paused until the next open/save",
                    crate::file_drop::path_notice_line(parent)
                );
            }
        }
        return;
    }
    // `EnableRaisingEvents = false` around `SaveFile`: events
    // observed while our write is in flight are dropped.
    if writing.load(Ordering::SeqCst) {
        return;
    }
    // Rescan notice (inotify queue overflow, FSEvents
    // MUST_SCAN_SUBDIRS): the backend dropped events, so an external
    // change to the watched file may have been among them and will
    // never be delivered. The notice carries no usable path — queue
    // the reload prompt for the watched file itself rather than
    // silently keeping a stale document that the next Save would
    // write over the external version. The watch itself stays valid
    // after a rescan notice (unlike a backend error), so `dead` is
    // not set. Known content is recognised by bytes with no TTL, so
    // neither an overflow caused by our write alone nor rescan churn
    // from sibling files long after the last load/save/decline
    // prompts for content that provably has not changed.
    if event.need_rescan() {
        if !is_self_write_echo(watched, watched, self_writes, false) {
            queue_pending(pending, watched.to_path_buf());
        }
        return;
    }
    // `Create` counts too: delete + recreate is an external
    // replacement like rename-over, but some shapes raise no
    // `Modify` at all — recreating by hard link, or retargeting
    // a symlink with unlink + symlink (`ln -sf`) — so filtering
    // it out silently missed the new content and the next Save
    // overwrote it unseen. Our own first save creates via
    // tmp + rename inside the `writing` window (dropped above)
    // and its rename echo is content-suppressed below.
    if !matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Modify(
                ModifyKind::Data(_)
                    | ModifyKind::Any
                    | ModifyKind::Other
                    | ModifyKind::Name(RenameMode::To | RenameMode::Any)
            )
    ) {
        return;
    }
    for p in event.paths {
        // Only react to the watched file itself (the watcher
        // covers the whole directory, like FSW's Filter). Match
        // the full path, not just the name: a same-named file in
        // a subdirectory must not prompt for the open macro. The
        // candidate is computed ONCE and reused for the match, the
        // echo check and the queued spelling — canonicalising the
        // parent separately for each tripled the filesystem probes
        // on this thread per event. The alias spelling (opened
        // through a symlink) matches the same way, so retargeting
        // the link queues even though the canonical target is
        // untouched.
        let candidate = event_candidate(&p, watched);
        let candidate = if candidate_matches(&p, &candidate, watched) {
            candidate
        } else if let Some(alias) = alias {
            let alias_candidate = event_candidate(&p, alias);
            if !candidate_matches(&p, &alias_candidate, alias) {
                continue;
            }
            alias_candidate
        } else {
            continue;
        };
        if is_self_write_echo(&p, &candidate, self_writes, true) {
            continue;
        }
        // Queue the parent-canonicalised spelling, not the raw event
        // path: the same file reported through a symlinked parent
        // and canonically is one change, and exact-match coalescing
        // on raw spellings queued the identical prompt twice. The
        // final component stays unresolved, matching
        // `event_path_matches`.
        queue_pending(pending, candidate);
    }
}

/// Whether a notify event path is the watched file. Compares the
/// parent-canonicalized spelling (final component NOT resolved, so
/// replacing the watched file with a symlink still counts as a
/// change to it) against the canonical `watched` path — event paths
/// may spell the parent through a symlink or, on Windows, without
/// the `\\?\` prefix `canonicalize` adds. On case-insensitive
/// filesystems the event may also carry a different case than the
/// path the file was opened with.
fn event_candidate(event_path: &Path, watched: &Path) -> PathBuf {
    match (event_path.parent(), event_path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            // The backend reports paths under the directory as it
            // was armed, so the common case — parent already
            // spelled exactly like the watched parent — needs no
            // filesystem probe at all. Without this, EVERY event
            // in the watched directory (each sibling save, build
            // artifact, …) canonicalised the same parent on the
            // notify thread, serialising event delivery behind
            // share latency and dropping events to queue overflow
            // on a slow share. Only a differently-spelled parent
            // (symlink alias, missing `\\?\` prefix) probes, and
            // that probe is bounded + cached by `canon`.
            if Some(parent) == watched.parent() {
                event_path.to_path_buf()
            } else {
                canon(parent).join(name)
            }
        }
        _ => event_path.to_path_buf(),
    }
}

fn candidate_matches(event_path: &Path, candidate: &Path, watched: &Path) -> bool {
    // The raw spelling too: when `canon` fell back lexically for
    // a dead share, `watched` IS the as-armed spelling and the
    // backend reports events in exactly that spelling, while the
    // candidate may have canonicalised the parent in the
    // meantime (share recovered) — either spelling is the file.
    if candidate == watched || lexical(event_path) == watched {
        return true;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        candidate.to_string_lossy().to_lowercase() == watched.to_string_lossy().to_lowercase()
            || lexical(event_path).to_string_lossy().to_lowercase()
                == watched.to_string_lossy().to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

fn event_path_matches(event_path: &Path, watched: &Path) -> bool {
    candidate_matches(event_path, &event_candidate(event_path, watched), watched)
}

/// Whether `sync_file_watch` must (re)arm for `target`: no watcher
/// yet (including a previous arm that failed — the next Open/Save
/// retries), a watcher on a different file, or a watcher whose
/// backend died. A live watcher on the same file is kept.
/// Whether the shell tick may show queued reload prompts now. The
/// prompt is deferred — never dropped — while a counted modal
/// dialog (edit dialog, startup gate, Welcome), the Welcome flag
/// (set before its counted slot lands), or playback/recording is
/// live: a Yes reloads the document
/// immediately, which would orphan the open edit dialog's pending
/// state, let Welcome's Record/recent choices overwrite the
/// reloaded file, or swap the recorder collection under a running
/// macro (and the prompt's own clicks would be captured by a live
/// recording). Queued prompts coalesce while deferred, and the
/// save/load stale-prompt clearing still applies, so deferring
/// cannot resurrect a prompt for content already incorporated.
pub fn should_prompt_file_watch(
    modal_dialog_blocks: bool,
    welcome_open: bool,
    transport_live: bool,
) -> bool {
    !modal_dialog_blocks && !welcome_open && !transport_live
}

/// Whether the reload prompt's Enter/default button must be No.
/// The prompt is unsolicited — it appears on an external change,
/// possibly while the user is typing in the editor — so when a Yes
/// would discard unsaved changes, a stray Enter must land on the
/// safe answer. A clean document (or an untitled one, where Yes
/// reloads nothing) keeps the usual Yes default. Prompts the user
/// deliberately triggered (discard on Open/New, record overwrite)
/// keep Yes: Enter there confirms the action they just asked for.
pub fn reload_prompt_default_no(dirty: bool, has_current_file: bool) -> bool {
    dirty && has_current_file
}

/// Body text for the reload Yes/No prompt. A Yes reloads the current
/// file over the open document, so when that document holds unsaved
/// changes the prompt must say they will be discarded — the plain
/// "changed by another program" wording gives no hint that answering
/// Yes loses work, unlike the dirty discard prompt shown by every
/// other document-replacing path (Open, forwarded open, drop). No
/// keeps the document untouched. When there is no current file (the
/// watcher outlives `New`), a Yes reloads nothing, so no discard
/// warning is due even if the untitled document is dirty.
pub fn reload_prompt_message(dirty: bool, has_current_file: bool) -> &'static str {
    if dirty && has_current_file {
        "The macro was changed by another program. Reload?\n\n\
         You have unsaved changes — reloading will discard them."
    } else {
        "The macro was changed by another program. Reload?"
    }
}

pub(crate) fn needs_rearm(current: Option<(&Path, bool)>, target: &Path) -> bool {
    match current {
        None => true,
        Some((path, dead)) => dead || path != target,
    }
}

impl FileWatch {
    /// `InitFileSystemWatcher` — watch `path`'s parent directory and
    /// filter events down to `path` itself (FSW's `Filter` semantics).
    /// Returns `None` when there is no parent to watch.
    pub fn watch(path: &Path) -> Option<Self> {
        // The as-opened spelling, when it differs from the
        // canonical target: either `path` itself spells it, or
        // the caller canonicalised moments ago and the registry
        // in `canon` still holds it.
        let spelling = lexical(path);
        let path = &canon(path);
        let parent = path.parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        let _ = path.file_name()?;
        let alias = if spelling != *path {
            Some(spelling)
        } else {
            let guard = CANON_STATE.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|st| {
                st.aliases.get(path).and_then(|(alias, at)| {
                    (alias != path && at.elapsed() < CANON_CACHE_TTL).then(|| alias.clone())
                })
            })
        }
        .filter(|alias| {
            alias.parent().is_some_and(|p| !p.as_os_str().is_empty()) && alias.file_name().is_some()
        });
        let watched_cb = path.to_path_buf();
        let alias_cb = alias.clone();

        let pending: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let self_writes: Arc<Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let writing = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));

        let pending_cb = Arc::clone(&pending);
        let self_writes_cb = Arc::clone(&self_writes);
        let writing_cb = Arc::clone(&writing);
        let dead_cb = Arc::clone(&dead);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            // The callback can run on notify's FSEvents backend thread —
            // a panic must not unwind across that boundary.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                notify_cb(
                    res,
                    &watched_cb,
                    alias_cb.as_deref(),
                    &pending_cb,
                    &self_writes_cb,
                    &writing_cb,
                    &dead_cb,
                )
            }));
        })
        .map_err(|e| {
            openrecorder_engine::err_line!(
                "openrecorder: cannot create file watcher for {}: {e}; \
                 external-change prompts paused until the next open/save",
                crate::file_drop::path_notice_line(path)
            )
        })
        .ok()?;
        watcher
            .watch(parent, RecursiveMode::NonRecursive)
            .map_err(|e| {
                openrecorder_engine::err_line!(
                    "openrecorder: cannot watch {}: {e}; \
                     external-change prompts paused until the next open/save",
                    crate::file_drop::path_notice_line(parent)
                )
            })
            .ok()?;
        // Also watch the alias parent (unless it is the directory
        // already watched — the link sits beside its target, and
        // the callback matching covers it): retargeting the link
        // is an event there, not in the target's directory. A
        // failure here degrades to the canonical watch alone but
        // marks the watcher dead, so the next open/save retries
        // the full arm instead of silently never prompting for
        // a retarget.
        if let Some(alias_parent) = alias.as_deref().and_then(|a| a.parent()) {
            if alias_parent != parent
                && watcher
                    .watch(alias_parent, RecursiveMode::NonRecursive)
                    .is_err()
            {
                dead.store(true, Ordering::SeqCst);
                openrecorder_engine::err_line!(
                    "openrecorder: cannot watch {}; \
                     external-change prompts paused until the next open/save",
                    crate::file_drop::path_notice_line(alias_parent)
                );
            }
        }
        Some(Self {
            _watcher: watcher,
            pending,
            self_writes,
            writing,
            write_snapshot: Mutex::new(None),
            dead,
            watched: path.to_path_buf(),
            #[cfg(unix)]
            alias_parent_id: alias.as_deref().and_then(|a| a.parent()).and_then(dir_id),
            alias,
            #[cfg(unix)]
            parent_id: dir_id(parent),
        })
    }

    /// Arm self-write suppression — call BEFORE writing `path` with
    /// `content`, and pair with [`FileWatch::end_self_write`] after the
    /// write attempt (success or failure). Events during the write are
    /// dropped (`EnableRaisingEvents = false`); the post-write echo is
    /// dropped while the file still holds exactly `content`. Returns
    /// the pre-write disk snapshot for [`write_file_guarded`]'s
    /// pre-rename recheck (the same snapshot the end-of-write
    /// recheck uses, so the two checks describe one before-state).
    pub(crate) fn begin_self_write(&self, path: &Path, content: &[u8]) -> DiskSnapshot {
        self.begin_self_write_with_hook(path, content, None, &mut || {})
    }

    /// [`FileWatch::begin_self_write`] with a caller-taken
    /// before-state: the Save-As picker snapshots the target
    /// before its overwrite prompt, so a file appearing or
    /// changing while that prompt is open differs from the
    /// snapshot the guarded writer rechecks against instead of
    /// being absorbed into a fresh snapshot taken at write time
    /// and clobbered unasked.
    pub(crate) fn begin_self_write_expecting(
        &self,
        path: &Path,
        content: &[u8],
        snapshot: &DiskSnapshot,
    ) -> DiskSnapshot {
        self.begin_self_write_with_hook(path, content, Some(snapshot.clone()), &mut || {})
    }

    /// [`FileWatch::begin_self_write`] with a seam invoked
    /// immediately after the `writing` window opens, so tests can
    /// land an external write inside that window deterministically.
    fn begin_self_write_with_hook(
        &self,
        path: &Path,
        content: &[u8],
        expecting: Option<DiskSnapshot>,
        hook: &mut dyn FnMut(),
    ) -> DiskSnapshot {
        // Snapshot BEFORE the `writing` window opens: events
        // inside the window are dropped, so an external write
        // landing while this canonicalises (up to the canon
        // budget on a slow share) or snapshot-reads must either
        // queue its event (window not open yet) or differ from
        // the snapshot the guarded writer rechecks against
        // (window open). Opening the window first absorbed such
        // a write into the snapshot — event dropped, before-state
        // matching, rename over a change nobody saw. The caller's
        // write cannot echo before the entry below is stored:
        // it only starts once this returns.
        // Canonicalise ONCE and store under the lexical spelling
        // too, so the echo check hits whichever spelling the
        // backend reports even when `canon` fell back lexically
        // on a slow share.
        let key = canon(path);
        let lexical_key = lexical(path);
        let snapshot = expecting.unwrap_or_else(|| capture_disk_snapshot(path));
        *self
            .write_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some((key.clone(), lexical_key.clone(), snapshot.clone()));
        self.writing.store(true, Ordering::SeqCst);
        hook();
        let mut writes = self.self_writes.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        writes.insert(lexical_key, (content.to_vec(), now));
        writes.insert(key, (content.to_vec(), now));
        snapshot
    }

    /// Re-arm event delivery after [`FileWatch::begin_self_write`];
    /// `write_succeeded` is whether the caller's write reported
    /// success, which the end-of-write recheck needs to tell a
    /// failed save (disk still holds the pre-write bytes) from an
    /// external revert to those same bytes after a landed save.
    pub fn end_self_write(&self, write_succeeded: bool) {
        self.end_self_write_with_hook(write_succeeded, &mut || {})
    }

    /// [`FileWatch::end_self_write`] with a seam invoked after the
    /// end-of-write recheck, so tests can land an external write
    /// (and deliver its event) in the tail of the `writing`
    /// window deterministically.
    fn end_self_write_with_hook(&self, write_succeeded: bool, hook: &mut dyn FnMut()) {
        // The suppression TTL runs from the END of the write, not
        // its start: echoes arrive after the write returns, so a
        // slow save (large macro with embedded images, network
        // drive) lasting longer than `SELF_WRITE_TTL` would
        // otherwise see its own echo treated as an external change
        // and prompt "Reload?" — answering Yes would then reload
        // the just-saved content over edits made since. Refresh
        // before clearing `writing`, so an echo landing between the
        // two stores still sees a fresh entry.
        let now = std::time::Instant::now();
        for (_, at) in self
            .self_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values_mut()
        {
            *at = now;
        }
        // Close the window BEFORE the recheck below, not after:
        // an external write landing after the recheck read the
        // disk but before the window closed had its event dropped
        // with the recheck already passed, so no prompt queued
        // and the next save's snapshot absorbed it. With the
        // window closed first, such a write queues its event
        // normally (coalescing with the recheck's own queueing),
        // while our write's echo is still recognised by the
        // refreshed content entry above.
        self.writing.store(false, Ordering::SeqCst);
        // End-of-write recheck: an external overwrite landing after
        // our rename but before this call had its notify event
        // dropped by the `writing` window, so no prompt would ever
        // queue and the next Save would silently overwrite the
        // external version. After a SUCCESSFUL write the disk must
        // hold exactly the written bytes — anything else is that
        // external overwrite, including a revert to the exact
        // pre-write bytes (a sync client or checkout restoring the
        // old version), which matching the snapshot alone cannot
        // tell from a failed save. After a FAILED write, a disk
        // matching neither the pre-write snapshot (nothing landed)
        // nor the written bytes (the rename landed before the
        // error) is the external overwrite — including the abort
        // [`write_file_guarded`] raises when its pre-rename
        // recheck catches a change that landed while staging, so
        // that abort queues the reload prompt here.
        let snapshot = self
            .write_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some((key, lexical_key, before)) = snapshot {
            let written = self
                .self_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .map(|(bytes, _)| bytes.clone());
            // Bound the recheck read by the larger known content
            // (both already in RAM), not the macro cap: a save
            // larger than the cap must still compare equal to
            // itself instead of reading back as `None` and
            // prompting for its own echo.
            let cap = before
                .bytes_len()
                .max(written.as_ref().map_or(0, |b| b.len() as u64));
            let current = read_macro_bytes_bounded(&key, cap);
            let external = if write_succeeded && written.is_some() {
                current != written
            } else if current.is_some() && current == written {
                // The rename landed before the error (or an
                // external writer wrote exactly our bytes):
                // disk already holds the document, nothing to
                // reload.
                false
            } else {
                !before.matches_current(&key)
            };
            if external {
                queue_pending(&self.pending, key);
            } else if !write_succeeded {
                // Nothing landed and the disk still holds the
                // before-state: the known content is that
                // before-state again, not the attempted bytes
                // `begin_self_write` stored. Leaving the attempt
                // recorded made a later rescan notice prompt for
                // unchanged content (and a retry of the save read
                // as an unseen external change).
                if let DiskState::Bytes { bytes, .. } = &before.inner.state {
                    if current.as_deref() == Some(bytes.as_slice()) {
                        let now = std::time::Instant::now();
                        let mut writes = self.self_writes.lock().unwrap_or_else(|e| e.into_inner());
                        writes.insert(lexical_key, (bytes.clone(), now));
                        writes.insert(key, (bytes.clone(), now));
                    }
                }
            }
        }
        hook();
    }

    /// Whether the disk at `path` holds content the user has not
    /// acknowledged — neither the last known (loaded / saved /
    /// declined) bytes nor exactly `new_bytes` about to be
    /// written. `Some(disk_bytes)` is that unacknowledged
    /// content (`None` inside when it cannot be read back within
    /// the macro cap: oversize, unreadable, or not a regular
    /// file); the outer `None` means saving may proceed: no
    /// known content for this path (watcher freshly armed), the
    /// file is gone (recreating it is the save's job), the disk
    /// still holds the known bytes, or it already holds exactly
    /// what would be written. A probe error other than missing
    /// also proceeds, so the guarded writer surfaces the real
    /// error instead of an invented external change.
    pub fn unacknowledged_disk_change(
        &self,
        path: &Path,
        new_bytes: &[u8],
    ) -> Option<Option<Vec<u8>>> {
        let key = canon(path);
        // The opened spelling, not just the canonical target at
        // arm time: after a symlink retarget the link canonicalises
        // to the new target while `watched` still names the old
        // one, and bailing out here let a dirty Save write through
        // the link over content nobody had acknowledged.
        if self.watched != key && !self.matches_opened_path(path) {
            return None;
        }
        let known = {
            let writes = self.self_writes.lock().unwrap_or_else(|e| e.into_inner());
            writes
                .get(&key)
                .or_else(|| writes.get(&lexical(path)))
                .or_else(|| writes.get(&self.watched))
                .or_else(|| self.alias.as_ref().and_then(|alias| writes.get(alias)))
                .map(|(bytes, _)| bytes.clone())?
        };
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return None,
            Ok(md) if !md.is_file() => return Some(None),
            Ok(_) => {}
        }
        // Bounded by the larger content already in RAM: a disk
        // file larger than both differs from both by size alone,
        // and its bytes are then read at the macro cap only so
        // the caller can note them as acknowledged.
        let cap = known.len().max(new_bytes.len()) as u64;
        match read_macro_bytes_bounded(path, cap) {
            Some(disk) if disk == known || disk == new_bytes => None,
            Some(disk) => Some(Some(disk)),
            None => Some(read_macro_bytes_capped(path)),
        }
    }

    /// Queue the reload prompt for `path` (coalesced like a
    /// watcher event) — for a change detected by a save refusal
    /// rather than by the backend, whose event may have been
    /// missed or already drained.
    pub fn queue_reload_prompt(&self, path: &Path) {
        queue_pending(&self.pending, canon(path));
    }

    /// Note content the user has already incorporated (reload) or
    /// declined, so a late duplicate event for that same change —
    /// FSEvents latency, Windows repeat notifications delivered
    /// after the prompt was answered — does not prompt a second
    /// time. Same content-keyed, TTL-bounded suppression as a
    /// self-write echo: a genuinely new overwrite has different
    /// bytes and still queues. A duplicate that already queued
    /// while the prompt was up (rescan churn, repeat notifications)
    /// is dropped too, but only while the file still holds exactly
    /// `content` — a newer overwrite queued during the prompt has
    /// different bytes on disk and must still prompt.
    pub fn note_known_content(&self, path: &Path, content: &[u8]) {
        let key = canon(path);
        let lexical_key = lexical(path);
        {
            let mut writes = self.self_writes.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            writes.insert(lexical_key.clone(), (content.to_vec(), now));
            writes.insert(key.clone(), (content.to_vec(), now));
        }
        if read_macro_bytes_bounded(path, content.len() as u64).is_some_and(|cur| cur == content) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                // Also drop queued spellings of the opened path
                // itself (a rescan queues the old canonical target
                // after a retarget): the disk holds exactly the
                // acknowledged bytes, so every such prompt is a
                // duplicate of this change.
                .retain(|p| {
                    p != &key
                        && p != &lexical_key
                        && canon(p) != key
                        && !self.matches_opened_path(p)
                });
        }
    }

    /// Drain queued change events (called from the shell tick).
    pub fn take_pending(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Drop queued prompts without showing them. Callers must first
    /// verify the file still holds exactly the content they just
    /// loaded/saved — then every queued prompt refers to a change
    /// already incorporated or overwritten, and a change landing
    /// after the check queues (and prompts) afresh.
    pub fn clear_pending(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Queued prompt count (for tests/diagnostics).
    pub fn pending_len(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Whether the backend reported an error after arming — the
    /// watch can no longer be trusted to deliver.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// Whether the parent directory at the watched path is no
    /// longer the directory this watch was armed on (renamed/
    /// deleted and recreated, or gone entirely) — the OS watch is
    /// stranded on the old inode even if no backend error or
    /// parent-gone event was delivered, so `sync_file_watch` must
    /// re-arm instead of keeping it for the matching path.
    pub fn is_stale(&self) -> bool {
        #[cfg(unix)]
        {
            let canonical_stale = match (self.parent_id, self.watched.parent()) {
                (Some(armed), Some(parent)) => dir_id(parent) != Some(armed),
                _ => false,
            };
            let alias_stale = match (
                self.alias_parent_id,
                self.alias.as_deref().and_then(|a| a.parent()),
            ) {
                (Some(armed), Some(parent)) => dir_id(parent) != Some(armed),
                _ => false,
            };
            canonical_stale || alias_stale
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub fn watched_path(&self) -> &Path {
        &self.watched
    }

    /// Whether `path` spells the file this watcher was armed for:
    /// the canonical target, the as-opened alias, or either with
    /// the parent canonicalised (the spelling notify events and
    /// queued prompts carry). This is the identity that survives
    /// a symlink retarget — `canon(path)` then names the NEW
    /// target and no longer equals `watched`, so comparisons
    /// keyed on the canonical target alone (decline, dirty-Save
    /// guard, re-arm inheritance) must go through here instead.
    pub(crate) fn matches_opened_path(&self, path: &Path) -> bool {
        let spelling = lexical(path);
        if spelling == self.watched || self.alias.as_deref() == Some(spelling.as_path()) {
            return true;
        }
        // Parent-canonicalised form (final component unresolved,
        // like `event_candidate`): a queued prompt for a link in a
        // symlinked directory spells the parent resolved, while
        // the alias keeps the as-opened parent.
        let parent_canon = |p: &Path| match (p.parent(), p.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                canon(parent).join(name)
            }
            _ => p.to_path_buf(),
        };
        let candidate = parent_canon(&spelling);
        candidate == self.watched
            || self
                .alias
                .as_deref()
                .is_some_and(|alias| candidate == parent_canon(alias))
            || canon(path) == self.watched
    }

    /// Carry a replaced watcher's queued prompts and known
    /// (loaded/saved/declined) content into this fresh watcher on
    /// the same file. A same-path re-arm (backend died, parent
    /// directory recreated) otherwise drops both: a prompt queued
    /// while a modal/transport deferred it never fires, and with
    /// no known content the next dirty Save has nothing to compare
    /// the disk against, so an external version that landed while
    /// the old watch was stranded is overwritten unseen. Entries
    /// keep their original timestamps, so self-write echo
    /// suppression still expires on schedule.
    pub(crate) fn inherit_state_from(&self, old: &FileWatch) {
        for path in old
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect::<Vec<_>>()
        {
            queue_pending(&self.pending, path);
        }
        let mut writes = self.self_writes.lock().unwrap_or_else(|e| e.into_inner());
        for (path, entry) in old
            .self_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            writes.entry(path.clone()).or_insert_with(|| entry.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Poll `take_pending` until the queue is non-empty or `timeout`
    /// elapses. notify/FSEvents delivery latency under parallel
    /// `cargo test` load can exceed a fixed sleep, so non-empty
    /// assertions must wait on a deadline, not a constant.
    fn wait_pending(w: &FileWatch, timeout: Duration) -> Vec<PathBuf> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let pending = w.take_pending();
            if !pending.is_empty() || std::time::Instant::now() >= deadline {
                return pending;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Drain until the queue has stayed empty for `quiet` (hard cap
    /// `max_total`) and return everything seen. Used for negative
    /// assertions: the caller pairs it with a sentinel delivery proof
    /// so an empty result isn't vacuous.
    fn drain_until_quiet(w: &FileWatch, quiet: Duration, max_total: Duration) -> Vec<PathBuf> {
        let start = std::time::Instant::now();
        let mut last_event = start;
        let mut out = Vec::new();
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let batch = w.take_pending();
            if batch.is_empty() {
                if last_event.elapsed() >= quiet || start.elapsed() >= max_total {
                    break;
                }
            } else {
                last_event = std::time::Instant::now();
                out.extend(batch);
            }
        }
        out
    }

    /// The snapshot/comparison reads must fail fast (None) on a
    /// watched path swapped for a non-regular file or grown past
    /// the cap, instead of blocking on a writer-less FIFO, streaming
    /// a device, or loading a huge replacement whole — while a
    /// regular macro (also through a symlink) reads exactly.
    #[cfg(unix)]
    #[test]
    fn bounded_macro_read_rejects_non_regular_and_oversize() {
        let dir = std::env::temp_dir().join(format!("orw-bounded-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        std::fs::write(&real, "DELAY : 1\n").unwrap();
        assert_eq!(read_macro_bytes_bounded(&real, 10).unwrap(), b"DELAY : 1\n");
        // One byte under the file's length: None, never truncated.
        assert_eq!(read_macro_bytes_bounded(&real, 9), None);
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_macro_bytes_capped(&link).unwrap(), b"DELAY : 1\n");
        // Symlink repointed at an endless device, a writer-less FIFO
        // (opening it would block this test forever), a socket and a
        // directory all yield None without being opened/read.
        let dev_link = dir.join("dev.mcr");
        std::os::unix::fs::symlink("/dev/zero", &dev_link).unwrap();
        assert_eq!(read_macro_bytes_capped(&dev_link), None);
        let fifo = dir.join("fifo.mcr");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        assert_eq!(read_macro_bytes_capped(&fifo), None);
        let sock = dir.join("sock.mcr");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert_eq!(read_macro_bytes_capped(&sock), None);
        assert_eq!(read_macro_bytes_capped(&dir), None);
        assert_eq!(read_macro_bytes_capped(&dir.join("missing.mcr")), None);
        // Oversize regular file (sparse): rejected from metadata.
        let huge = dir.join("huge.mcr");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(openrecorder_engine::mcr::MAX_MACRO_FILE_BYTES + 1)
            .unwrap();
        assert_eq!(read_macro_bytes_capped(&huge), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The metadata probe alone cannot close the swap window: a
    /// regular macro replaced by a writer-less FIFO between the
    /// probe and the open must still fail fast (None), not park
    /// the notify/UI thread in `open` forever. The read runs on
    /// a side thread with a deadline so a regression fails this
    /// test instead of hanging the suite.
    #[cfg(unix)]
    #[test]
    fn bounded_macro_read_survives_fifo_swap_after_probe() {
        let dir = std::env::temp_dir().join(format!("orw-bounded-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("swap.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_file = file.clone();
        std::thread::spawn(move || {
            let mut swapped = false;
            let result = read_macro_bytes_bounded_with_hook(&worker_file, 1024, &mut || {
                if swapped {
                    return;
                }
                swapped = true;
                std::fs::remove_file(&worker_file).unwrap();
                assert!(std::process::Command::new("mkfifo")
                    .arg(&worker_file)
                    .status()
                    .unwrap()
                    .success());
            });
            let _ = tx.send(result);
        });
        let result = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("bounded read parked on a FIFO swapped in after the probe");
        assert_eq!(result, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows has no FIFO nodes, but the watched path swapped
    /// for (or a symlink repointed at) a named pipe
    /// (`\\.\pipe\...`) or character device (`CON`, `COM1`, ...)
    /// is the same hang as the unix FIFO above: `std` metadata
    /// calls both `is_file()` there (only directories and
    /// symlinks are not), so the metadata probe in
    /// `read_macro_bytes_bounded` waves them through to a read
    /// that parks on the notify/UI thread. The opened handle's
    /// `GetFileType` must be judged instead, disk only — the
    /// GUI macro loader's rule, since a snapshot/comparison
    /// read has no piped-macro allowance to honour. Pure so the
    /// table runs on Linux; values are the Win32 `FILE_TYPE_*`
    /// constants, with the `FILE_TYPE_REMOTE` bit masked off a
    /// remote disk.
    #[test]
    fn windows_file_type_only_disk_is_regular() {
        assert!(windows_file_type_is_regular_disk(0x0001)); // DISK
        assert!(windows_file_type_is_regular_disk(0x8001)); // REMOTE|DISK
        assert!(!windows_file_type_is_regular_disk(0x0000)); // UNKNOWN
        assert!(!windows_file_type_is_regular_disk(0x0002)); // CHAR (CON/COM/NUL)
        assert!(!windows_file_type_is_regular_disk(0x0003)); // PIPE (named pipe)
        assert!(!windows_file_type_is_regular_disk(0x8002)); // REMOTE|CHAR
        assert!(!windows_file_type_is_regular_disk(0x8003)); // REMOTE|PIPE
        assert!(!windows_file_type_is_regular_disk(0x8000)); // REMOTE alone
        assert!(!windows_file_type_is_regular_disk(0x0004)); // unassigned
    }

    /// `canon` on a not-yet-existing file must canonicalize the PARENT
    /// (which exists) and re-append the file name — macOS `/tmp` is a
    /// symlink to `/private/tmp`, so `temp_dir()` paths exercise the
    /// resolution. This is the first-Save-As path where the file itself
    /// can't be canonicalized.
    #[test]
    fn canon_canonicalizes_parent_when_file_missing() {
        let dir = std::env::temp_dir().join(format!("orw-canon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("not-yet.mcr");
        assert!(!missing.exists());
        let want = std::fs::canonicalize(&dir).unwrap().join("not-yet.mcr");
        assert_eq!(canon(&missing), want);
        // Sanity: an existing file canonicalizes directly to itself.
        let existing = dir.join("yes.mcr");
        std::fs::write(&existing, "x").unwrap();
        assert_eq!(canon(&existing), std::fs::canonicalize(&existing).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Watch armed on a path that does not exist yet (first Save-As in
    /// a symlinked temp dir): the parent-dir watch must still deliver
    /// the external create/modify once the file appears.
    #[test]
    fn watch_reports_external_write_to_previously_missing_file() {
        let dir = std::env::temp_dir().join(format!("orw-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("late.mcr");
        assert!(!file.exists());

        let w = FileWatch::watch(&file).expect("watcher");
        assert_eq!(w.watched_path(), &canon(&file));
        let _ = w.take_pending();

        // First write creates the file (Create-kind events are filtered
        // out like FSW's Changed-only subscription); the second write is
        // a Modify that must queue.
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        std::fs::write(&file, "DELAY : 2\n").unwrap();
        let pending = wait_pending(&w, Duration::from_secs(5));
        assert!(!pending.is_empty(), "external write to missing file missed");
        assert!(pending.iter().all(|p| p == &canon(&file)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_arms_and_reports_external_modify() {
        let dir = std::env::temp_dir().join(format!("orw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("watch-me.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        // Drop events for the pre-watch write still in flight.
        let _ = w.take_pending();
        // Our own write: arm suppression, echo must not queue. The
        // sentinel external write below proves the watcher still
        // delivers, so this empty drain isn't vacuous.
        w.begin_self_write(&file, b"DELAY : 2\n");
        std::fs::write(&file, "DELAY : 2\n").unwrap();
        w.end_self_write(true);
        assert!(
            drain_until_quiet(&w, Duration::from_millis(500), Duration::from_secs(5)).is_empty(),
            "self write echoed"
        );

        // External write -> queues (C# raises one Changed event per
        // notification with no debounce, so a single write can
        // legitimately produce several prompts).
        std::fs::write(&file, "DELAY : 3\n").unwrap();
        let pending = wait_pending(&w, Duration::from_secs(5));
        assert!(!pending.is_empty(), "external modify never delivered");
        assert!(pending.iter().all(|p| p == &canon(&file)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn self_write_echo_does_not_swallow_external_overwrite() {
        let dir = std::env::temp_dir().join(format!("orw3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("race.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();
        // Our write, then an external overwrite before the echo is
        // processed — the content compare must still fire.
        w.begin_self_write(&file, b"DELAY : 2\n");
        std::fs::write(&file, "DELAY : 2\n").unwrap();
        w.end_self_write(true);
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        let pending = wait_pending(&w, Duration::from_secs(5));
        assert!(!pending.is_empty(), "external overwrite missed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_ignores_other_files_in_same_dir() {
        let dir = std::env::temp_dir().join(format!("orw2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.mcr");
        let other = dir.join("b.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        std::fs::write(&other, "DELAY : 1\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();
        // Sentinel modify on the watched file proves the watcher is
        // delivering; the queue must then contain ONLY the watched
        // path — `b.mcr` events are filtered out by path inside
        // `notify_cb`, so any other path here is a real leak.
        std::fs::write(&other, "DELAY : 9\n").unwrap();
        std::fs::write(&file, "DELAY : 2\n").unwrap();
        let canon_file = canon(&file);
        let first = wait_pending(&w, Duration::from_secs(5));
        assert!(!first.is_empty(), "sentinel modify never delivered");
        assert!(first.iter().all(|p| p == &canon_file));
        for p in drain_until_quiet(&w, Duration::from_millis(500), Duration::from_secs(5)) {
            assert_eq!(&p, &canon_file, "event for non-watched file queued");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// External atomic save (write tmp + rename over the watched file —
    /// `sed -i`, git checkout, atomic-save editors, and this app's own
    /// `write_file_atomic` shape) must queue a reload prompt: on
    /// inotify/Windows it arrives as `Modify(Name(To))`, on FSEvents as
    /// `Modify(Name(Any))`. Our OWN atomic save must stay suppressed by
    /// the content-keyed self-write entry, and the external rename
    /// afterwards proves the watcher was delivering all along.
    #[test]
    fn watch_reports_external_atomic_rename_over() {
        let dir = std::env::temp_dir().join(format!("orw-rename-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("atomic.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();

        // Our own atomic save: tmp + rename over, suppression armed.
        let tmp = dir.join("atomic.mcr.tmp.ours");
        w.begin_self_write(&file, b"DELAY : 2\n");
        std::fs::write(&tmp, "DELAY : 2\n").unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        w.end_self_write(true);
        assert!(
            drain_until_quiet(&w, Duration::from_millis(500), Duration::from_secs(5)).is_empty(),
            "own atomic save echoed as external change"
        );

        // External atomic save: same shape, different bytes — must queue.
        let tmp = dir.join("atomic.mcr.tmp.theirs");
        std::fs::write(&tmp, "DELAY : 3\n").unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        let pending = wait_pending(&w, Duration::from_secs(5));
        assert!(
            !pending.is_empty(),
            "external atomic rename-over never delivered"
        );
        assert!(pending.iter().all(|p| p == &canon(&file)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `notify_cb` rename-mode matrix, driven directly: rename-OVER the
    /// watched file (`To`, FSEvents `Any`) queues; renaming it AWAY
    /// (`From`) and the inotify `Both` companion event (paths
    /// `[from, to]`, already covered by its `To` twin) must not.
    #[test]
    fn notify_cb_rename_modes() {
        use notify::event::RenameMode;
        let dir = std::env::temp_dir().join(format!("orw-renmodes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("modes.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let watched = canon(&file);
        let fire = |mode: RenameMode, paths: Vec<PathBuf>| {
            let mut ev = notify::Event::new(EventKind::Modify(ModifyKind::Name(mode)));
            for p in paths {
                ev = ev.add_path(p);
            }
            notify_cb(
                Ok(ev),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &AtomicBool::new(false),
            );
        };

        fire(RenameMode::To, vec![canon(&file)]);
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "rename-over (To) must queue"
        );
        // Drain like the shell tick; a second event for the same
        // path while one is still queued coalesces into it.
        pending.lock().unwrap().clear();
        fire(RenameMode::Any, vec![canon(&file)]);
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "rename-over (Any) must queue"
        );

        fire(RenameMode::From, vec![canon(&file)]);
        fire(
            RenameMode::Both,
            vec![canon(&file), dir.join("elsewhere.mcr")],
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "rename-away (From/Both) must not queue"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `notify_cb` driven directly — no watcher, no sleeps. Covers the
    /// `SELF_WRITE_TTL` expiry path the watcher tests cannot reach
    /// deterministically: a backdated entry must NOT suppress.
    #[test]
    fn self_write_suppression_expires_after_ttl() {
        let dir = std::env::temp_dir().join(format!("orw-ttl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ttl.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let watched = canon(&file);
        let event =
            || notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(canon(&file));

        // Fresh entry + identical bytes -> our own echo, suppressed.
        let bytes = std::fs::read(&file).unwrap();
        self_writes
            .lock()
            .unwrap()
            .insert(canon(&file), (bytes.clone(), std::time::Instant::now()));
        notify_cb(
            Ok(event()),
            &watched,
            None,
            &pending,
            &self_writes,
            &writing,
            &AtomicBool::new(false),
        );
        assert!(
            pending.lock().unwrap().is_empty(),
            "fresh self-write not suppressed"
        );

        // Same bytes but backdated beyond SELF_WRITE_TTL -> treated as
        // external, the event lands in pending.
        let stale = std::time::Instant::now()
            .checked_sub(SELF_WRITE_TTL + Duration::from_secs(1))
            .expect("instant backdated");
        self_writes
            .lock()
            .unwrap()
            .insert(canon(&file), (bytes.clone(), stale));
        notify_cb(
            Ok(event()),
            &watched,
            None,
            &pending,
            &self_writes,
            &writing,
            &AtomicBool::new(false),
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "expired self-write entry still suppressed"
        );

        // Fresh entry but the file's bytes changed (external overwrite
        // before the echo) -> must fire. Drain first: a second event
        // for the same path would coalesce into the queued one.
        pending.lock().unwrap().clear();
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        self_writes
            .lock()
            .unwrap()
            .insert(canon(&file), (bytes, std::time::Instant::now()));
        notify_cb(
            Ok(event()),
            &watched,
            None,
            &pending,
            &self_writes,
            &writing,
            &AtomicBool::new(false),
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "self-write entry swallowed an external overwrite"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A backend error delivered to the callback (inotify limit,
    /// queue overflow, watched dir removed) must mark the watcher
    /// dead so the next Open/Save re-arms — otherwise external
    /// changes stop prompting silently for the rest of the session.
    #[test]
    fn notify_cb_backend_error_marks_watcher_dead() {
        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let dead = AtomicBool::new(false);
        notify_cb(
            Err(notify::Error::generic("watch limit reached")),
            Path::new("/tmp/macro.mcr"),
            None,
            &pending,
            &self_writes,
            &writing,
            &dead,
        );
        assert!(dead.load(Ordering::SeqCst), "backend error not recorded");
        assert!(pending.lock().unwrap().is_empty());
    }

    /// One external save routinely produces several `Modify` events
    /// (truncate + write + close, Windows `ReadDirectoryChanges`
    /// repeats). While a prompt for the path is still queued, further
    /// events for the same path must coalesce into it — otherwise the
    /// shell shows the identical "Reload?" prompt once per event,
    /// including after the user already answered Yes and reloaded.
    #[test]
    fn notify_cb_coalesces_duplicate_pending_events() {
        let dir = std::env::temp_dir().join(format!("orw-coalesce-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let watched = canon(&file);
        for _ in 0..3 {
            let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(canon(&file));
            notify_cb(
                Ok(ev),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &AtomicBool::new(false),
            );
        }
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "duplicate events for one external save queued multiple prompts"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The filter must match the watched FILE, not just its name: an
    /// event for a same-named file in a subdirectory (recursive
    /// backends can deliver those) is not an external change to the
    /// open macro and must not prompt — Yes would reload the unchanged
    /// file over unsaved edits.
    #[test]
    fn notify_cb_ignores_same_named_file_in_subdirectory() {
        let dir = std::env::temp_dir().join(format!("orw-subdir-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let namesake = sub.join("macro.mcr");
        std::fs::write(&namesake, "DELAY : 9\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let watched = canon(&file);
        let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(canon(&namesake));
        notify_cb(
            Ok(ev),
            &watched,
            None,
            &pending,
            &self_writes,
            &writing,
            &AtomicBool::new(false),
        );
        assert!(
            pending.lock().unwrap().is_empty(),
            "same-named file in subdirectory queued a reload prompt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A rescan notice (inotify Q_OVERFLOW / FSEvents
    /// MUST_SCAN_SUBDIRS) means the backend dropped events: an
    /// external change to the watched file may never be delivered,
    /// so the notice itself must queue the reload prompt — filtering
    /// it out with the other non-`Modify` kinds left a stale
    /// document that the next Save silently wrote over the external
    /// version. It must still coalesce, respect the self-write
    /// window, and not prompt when the file provably still holds
    /// exactly our own saved bytes.
    #[test]
    fn notify_cb_rescan_queues_reload_prompt() {
        use notify::event::Flag;
        let dir = std::env::temp_dir().join(format!("orw-rescan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let dead = AtomicBool::new(false);
        let watched = canon(&file);
        let fire_rescan = || {
            let ev = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
            notify_cb(
                Ok(ev),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &dead,
            );
        };

        fire_rescan();
        assert_eq!(
            pending.lock().unwrap().as_slice(),
            [watched.clone()],
            "rescan notice did not queue a reload prompt"
        );
        assert!(
            !dead.load(Ordering::SeqCst),
            "rescan notice must not mark the (still valid) watch dead"
        );
        // A second notice while the prompt is queued coalesces.
        fire_rescan();
        assert_eq!(pending.lock().unwrap().len(), 1);

        // During our own write the notice is dropped like every
        // other event (`EnableRaisingEvents = false`).
        pending.lock().unwrap().clear();
        writing.store(true, Ordering::SeqCst);
        fire_rescan();
        writing.store(false, Ordering::SeqCst);
        assert!(
            pending.lock().unwrap().is_empty(),
            "rescan during self-write queued a prompt"
        );

        // After our save, a notice whose overflow was caused by the
        // save echo alone must not prompt while the file still holds
        // exactly the saved bytes…
        let bytes = std::fs::read(&file).unwrap();
        self_writes
            .lock()
            .unwrap()
            .insert(watched.clone(), (bytes, std::time::Instant::now()));
        fire_rescan();
        assert!(
            pending.lock().unwrap().is_empty(),
            "rescan after own save prompted despite identical bytes"
        );
        // …but if the dropped events included an external overwrite,
        // the bytes differ and the prompt must fire.
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        fire_rescan();
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "rescan swallowed an external overwrite"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rescan churn long after the last load/save/decline: the
    /// known-content entry has aged past `SELF_WRITE_TTL`, but the
    /// file still holds exactly those bytes, so repeated rescan
    /// notices (overflow from sibling files in a busy directory)
    /// must not re-prompt for unchanged content — answering each
    /// prompt only re-notes the same bytes for another TTL window,
    /// so the prompts would repeat indefinitely. A real `Changed`
    /// event for the same byte-identical content still prompts
    /// (TTL semantics unchanged), and a rescan after a genuine
    /// external overwrite still queues.
    #[test]
    fn notify_cb_rescan_churn_after_ttl_does_not_reprompt_known_content() {
        use notify::event::Flag;
        let dir = std::env::temp_dir().join(format!("orw-rescan-churn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let dead = AtomicBool::new(false);
        let watched = canon(&file);
        let stale = std::time::Instant::now()
            .checked_sub(SELF_WRITE_TTL + Duration::from_secs(60))
            .expect("instant backdated");
        self_writes
            .lock()
            .unwrap()
            .insert(watched.clone(), (b"DELAY : 1\n".to_vec(), stale));

        for _ in 0..3 {
            let ev = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
            notify_cb(
                Ok(ev),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &dead,
            );
        }
        assert!(
            pending.lock().unwrap().is_empty(),
            "rescan churn re-prompted for unchanged known content"
        );

        // A real Changed event past the TTL still prompts, even for
        // byte-identical content.
        let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(watched.clone());
        notify_cb(
            Ok(ev),
            &watched,
            None,
            &pending,
            &self_writes,
            &writing,
            &dead,
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "Changed past TTL no longer prompts"
        );
        pending.lock().unwrap().clear();

        // A rescan after a genuine external overwrite still queues:
        // the dropped events may have included that change.
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        let ev = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
        notify_cb(
            Ok(ev),
            &watched,
            None,
            &pending,
            &self_writes,
            &writing,
            &dead,
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "rescan after external overwrite was swallowed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A duplicate notice that queues while the reload prompt is
    /// already up (rescan churn / repeat notifications during the
    /// modal) must not prompt again after the user declines: noting
    /// the declined bytes drops the queued duplicate while the file
    /// still holds exactly those bytes. If a newer overwrite landed
    /// during the prompt, the queued entry survives and prompts for
    /// the new content.
    #[test]
    fn note_known_content_drops_duplicate_queued_during_prompt() {
        use notify::event::Flag;
        let dir = std::env::temp_dir().join(format!("orw-known-queued-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 2\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();
        let fire_rescan = |w: &FileWatch| {
            let ev = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
            notify_cb(
                Ok(ev),
                w.watched_path(),
                None,
                &w.pending,
                &w.self_writes,
                &w.writing,
                &w.dead,
            );
        };

        // Prompt for DELAY 2 is up (queue drained); churn queues a
        // duplicate behind it. Declining drops that duplicate.
        fire_rescan(&w);
        assert_eq!(w.pending_len(), 1, "duplicate did not queue");
        w.note_known_content(&file, b"DELAY : 2\n");
        assert_eq!(
            w.pending_len(),
            0,
            "queued duplicate survived the decline and would re-prompt"
        );

        // Newer overwrite during the prompt: noting the older
        // declined bytes must not swallow its queued prompt.
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        fire_rescan(&w);
        assert_eq!(w.pending_len(), 1, "newer change did not queue");
        w.note_known_content(&file, b"DELAY : 2\n");
        assert_eq!(
            w.pending_len(),
            1,
            "declining older bytes swallowed a newer overwrite's prompt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The self-write suppression TTL must run from the END of the
    /// write: a save slower than `SELF_WRITE_TTL` (large macro,
    /// network drive) otherwise sees its own post-write echo treated
    /// as an external change and prompts "Reload?" over edits made
    /// since the save. Simulated by backdating the entry between
    /// begin/end, as a long write would age it.
    #[test]
    fn end_self_write_refreshes_suppression_ttl() {
        let dir = std::env::temp_dir().join(format!("orw-slow-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 2\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();
        w.begin_self_write(&file, b"DELAY : 2\n");
        // Age the entry past the TTL, as a >5s write would.
        let stale = std::time::Instant::now()
            .checked_sub(SELF_WRITE_TTL + Duration::from_secs(1))
            .expect("instant backdated");
        for (_, at) in w.self_writes.lock().unwrap().values_mut() {
            *at = stale;
        }
        w.end_self_write(true);

        // The post-write echo, delivered directly for determinism.
        let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(canon(&file));
        notify_cb(
            Ok(ev),
            w.watched_path(),
            None,
            &w.pending,
            &w.self_writes,
            &w.writing,
            &w.dead,
        );
        assert_eq!(
            w.pending_len(),
            0,
            "echo of a slow save queued a reload prompt"
        );

        // Sentinel: an external overwrite afterwards still queues,
        // so the suppression above is not vacuous.
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        let pending = wait_pending(&w, Duration::from_secs(5));
        assert!(!pending.is_empty(), "external overwrite missed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Renaming or deleting the watched file's PARENT directory
    /// strands the OS watch on the old inode: a recreated directory
    /// at the same path is never watched, so external changes there
    /// stop prompting for the rest of the session — and
    /// `sync_file_watch` keeps the stranded watcher because the
    /// path still matches and no backend error was reported. The
    /// parent-gone events (inotify `DELETE_SELF`/`MOVE_SELF`, mapped
    /// to `Remove(Folder)` / `Modify(Name(From))` on the parent) must
    /// mark the watcher dead so the next Open/Save re-arms. Renaming
    /// or deleting the watched FILE itself must not: the directory
    /// watch stays valid and a recreate at the same path is seen.
    #[test]
    fn notify_cb_parent_gone_marks_watcher_dead() {
        use notify::event::RemoveKind;
        let dir = std::env::temp_dir().join(format!("orw-parent-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let watched = canon(&file);
        let parent = watched.parent().unwrap().to_path_buf();

        let fire = |kind: EventKind, path: PathBuf| -> bool {
            let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
            let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
                Mutex::new(HashMap::new());
            let writing = AtomicBool::new(false);
            let dead = AtomicBool::new(false);
            let ev = notify::Event::new(kind).add_path(path);
            notify_cb(
                Ok(ev),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &dead,
            );
            assert!(pending.lock().unwrap().is_empty(), "parent-gone queued");
            dead.load(Ordering::SeqCst)
        };

        assert!(
            fire(EventKind::Remove(RemoveKind::Folder), parent.clone()),
            "parent deleted did not mark watcher dead"
        );
        assert!(
            fire(
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                parent
            ),
            "parent renamed away did not mark watcher dead"
        );
        assert!(
            !fire(EventKind::Remove(RemoveKind::File), watched.clone()),
            "watched file deleted marked watcher dead"
        );
        assert!(
            !fire(
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                watched.clone()
            ),
            "watched file renamed away marked watcher dead"
        );
        assert!(
            !fire(EventKind::Remove(RemoveKind::Folder), dir.join("sub")),
            "unrelated subdir removal marked watcher dead"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After the user reloads (or declines) an external change, a
    /// late duplicate event for that same change — FSEvents latency,
    /// Windows repeat notifications — must not prompt again for
    /// content already incorporated/declined. Noting the known bytes
    /// suppresses the duplicate; a genuinely new overwrite (different
    /// bytes) still queues.
    #[test]
    fn note_known_content_suppresses_late_duplicate_event() {
        let dir = std::env::temp_dir().join(format!("orw-known-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 2\n").unwrap();

        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();
        w.note_known_content(&file, b"DELAY : 2\n");

        let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(canon(&file));
        notify_cb(
            Ok(ev),
            w.watched_path(),
            None,
            &w.pending,
            &w.self_writes,
            &w.writing,
            &w.dead,
        );
        assert_eq!(
            w.pending_len(),
            0,
            "late duplicate of known content queued a second prompt"
        );

        // Sentinel: new external content still queues.
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        let pending = wait_pending(&w, Duration::from_secs(5));
        assert!(!pending.is_empty(), "new external change missed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An external overwrite landing while our own save is in flight
    /// (after our rename, before `end_self_write`) has its notify
    /// event dropped by the `writing` window — without a recheck at
    /// the end of the write no prompt ever queues, and the next Save
    /// silently overwrites the external version. The recheck must
    /// queue it, while a normal save (disk holds exactly our bytes)
    /// and a failed save (disk still holds the pre-write bytes)
    /// queue nothing. A revert to the exact pre-write bytes after
    /// a landed save is an external overwrite, not a failed save.
    #[test]
    fn end_self_write_rechecks_for_external_overwrite_during_write() {
        let dir = std::env::temp_dir().join(format!("orw-during-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();

        // Normal save: disk holds exactly the written bytes.
        w.begin_self_write(&file, b"DELAY : 2\n");
        std::fs::write(&file, "DELAY : 2\n").unwrap();
        w.end_self_write(true);
        assert_eq!(w.pending_len(), 0, "normal save queued a prompt");

        // Failed save: the write never landed, disk is unchanged.
        w.begin_self_write(&file, b"DELAY : 3\n");
        w.end_self_write(false);
        assert_eq!(w.pending_len(), 0, "failed save queued a prompt");

        // External overwrite after our write landed but before the
        // write window closed: its event is dropped as in-window,
        // so only the end-of-write recheck can surface it.
        w.begin_self_write(&file, b"DELAY : 4\n");
        std::fs::write(&file, "DELAY : 4\n").unwrap();
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        w.end_self_write(true);
        assert_eq!(
            w.pending_len(),
            1,
            "external overwrite during the write window was swallowed"
        );
        let _ = w.take_pending();

        // External REVERT to the exact pre-write bytes after our
        // write landed (a sync client or checkout restoring the old
        // version): disk no longer holds the just-saved document,
        // so this must prompt too — it is not a failed save, even
        // though the bytes match the pre-write snapshot. The sleep
        // lets the revert's notify event arrive (and be dropped)
        // while the write window is still open, so only the
        // end-of-write recheck can surface it.
        w.begin_self_write(&file, b"DELAY : 4\n");
        std::fs::write(&file, "DELAY : 4\n").unwrap();
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        w.end_self_write(true);
        assert_eq!(
            w.pending_len(),
            1,
            "external revert to pre-write bytes during the write window was swallowed"
        );
        let _ = w.take_pending();

        // Failed save whose rename landed before the error (disk
        // holds exactly the written bytes): no prompt.
        w.begin_self_write(&file, b"DELAY : 5\n");
        std::fs::write(&file, "DELAY : 5\n").unwrap();
        w.end_self_write(false);
        assert_eq!(w.pending_len(), 0, "failed-but-landed save queued a prompt");

        // Failed save with an external overwrite inside the
        // window: disk matches neither snapshot nor written bytes.
        w.begin_self_write(&file, b"DELAY : 6\n");
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        w.end_self_write(false);
        assert_eq!(
            w.pending_len(),
            1,
            "external overwrite during a failed save was swallowed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_prompt_is_deferred_by_modal_welcome_or_transport() {
        assert!(should_prompt_file_watch(false, false, false));
        // A Yes under an open edit dialog would reload the document
        // out from under its pending state.
        assert!(!should_prompt_file_watch(true, false, false));
        // The Welcome flag alone (pre-count window) must defer
        // on its own or its choices overwrite the reloaded file.
        assert!(!should_prompt_file_watch(false, true, false));
        // Mid-transport a Yes swaps the recorder collection under
        // the running macro; the prompt waits for it to finish.
        assert!(!should_prompt_file_watch(false, false, true));
    }

    #[test]
    fn reload_prompt_warns_about_unsaved_changes_only_when_yes_discards_them() {
        // Clean document: the plain prompt, nothing at risk.
        assert_eq!(
            reload_prompt_message(false, true),
            "The macro was changed by another program. Reload?"
        );
        // Dirty document backed by the watched file: Yes reloads
        // over the unsaved edits, so the prompt must name that loss
        // before the user answers.
        let dirty = reload_prompt_message(true, true);
        assert!(
            dirty.contains("changed by another program"),
            "dirty prompt lost the external-change context: {dirty:?}"
        );
        assert!(
            dirty.contains("unsaved changes") && dirty.contains("discard"),
            "dirty prompt does not warn that Yes discards unsaved changes: {dirty:?}"
        );
        // Dirty but untitled (watcher outlived `New`): Yes reloads
        // nothing, so warning about a discard would be false.
        assert_eq!(
            reload_prompt_message(true, false),
            "The macro was changed by another program. Reload?"
        );
    }

    #[test]
    fn reload_prompt_defaults_to_no_only_when_yes_discards_unsaved_changes() {
        // Unsolicited prompt + dirty backed document: a stray Enter
        // must not discard the unsaved edits.
        assert!(reload_prompt_default_no(true, true));
        // Clean: nothing to lose, Yes stays the default.
        assert!(!reload_prompt_default_no(false, true));
        // Untitled: Yes reloads nothing, Yes stays the default.
        assert!(!reload_prompt_default_no(true, false));
        assert!(!reload_prompt_default_no(false, false));
    }

    #[test]
    fn needs_rearm_matrix() {
        let target = Path::new("/tmp/macro.mcr");
        // No watcher (never armed, or the last arm failed): retry.
        assert!(needs_rearm(None, target));
        // Live watcher on the same file: keep.
        assert!(!needs_rearm(Some((target, false)), target));
        // Dead watcher on the same file: re-arm.
        assert!(needs_rearm(Some((target, true)), target));
        // Different file: re-arm regardless of health.
        assert!(needs_rearm(
            Some((Path::new("/tmp/other.mcr"), false)),
            target
        ));
    }

    /// Same watched file reported under two spellings (symlinked
    /// parent vs canonical) is ONE external change: the queue must
    /// coalesce on the canonicalised identity, not the raw event
    /// spelling, or the shell shows the identical "Reload?" prompt
    /// twice.
    #[cfg(unix)]
    #[test]
    fn notify_cb_coalesces_same_file_under_different_spellings() {
        let dir = std::env::temp_dir().join(format!("orw-spelling-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let file = real.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let watched = canon(&file);
        for p in [link.join("macro.mcr"), canon(&file)] {
            let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(p);
            notify_cb(
                Ok(ev),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &AtomicBool::new(false),
            );
        }
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "same file under two spellings queued duplicate prompts"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Bounded `canon`: a probe stuck inside the filesystem (dead
    /// share) must return the lexical spelling within the budget,
    /// register the spelling as skipped so repeats do not re-probe
    /// (or park another worker), and probe again once the skip
    /// expires — recovery is what re-arms a lexical-fallback watch
    /// canonically on the next open/save. Deterministic: the fake
    /// probe blocks on a channel the test releases, no network.
    #[test]
    fn canon_timeout_falls_back_lexically_and_is_remembered() {
        use std::sync::atomic::AtomicUsize;
        let state: Mutex<Option<CanonState>> = Mutex::new(None);
        let probes = Arc::new(AtomicUsize::new(0));
        let slow = Arc::new(AtomicBool::new(true));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let path = Path::new("/dead-share/macros/macro.mcr");
        let budget = Duration::from_millis(30);
        let skip_ttl = Duration::from_secs(300);
        let now = std::time::Instant::now();
        let make_probe = |probes: &Arc<AtomicUsize>, slow: &Arc<AtomicBool>| {
            let probes = Arc::clone(probes);
            let slow = Arc::clone(slow);
            let release_rx = Arc::clone(&release_rx);
            move |spelling: PathBuf| {
                probes.fetch_add(1, Ordering::SeqCst);
                if slow.load(Ordering::SeqCst) {
                    // Parked inside the filesystem call until the
                    // test releases it (bounded so a failed assert
                    // cannot leak a thread forever).
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                    spelling
                } else {
                    PathBuf::from("/resolved/macros/macro.mcr")
                }
            }
        };

        let started = std::time::Instant::now();
        let got = canon_with(
            path,
            &state,
            budget,
            CANON_CACHE_TTL,
            skip_ttl,
            now,
            make_probe(&probes, &slow),
        );
        assert_eq!(got, path, "timeout must fall back to the lexical spelling");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "canon blocked past its budget on a dead share"
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Still inside the skip window: no re-probe, no second
        // parked worker, same lexical identity.
        let got = canon_with(
            path,
            &state,
            budget,
            CANON_CACHE_TTL,
            skip_ttl,
            now + Duration::from_secs(60),
            make_probe(&probes, &slow),
        );
        assert_eq!(got, path);
        assert_eq!(
            probes.load(Ordering::SeqCst),
            1,
            "skipped spelling re-probed"
        );

        // Skip expired and the share is back: probe again and get
        // the canonical identity (which differs from the lexical
        // fallback, so `sync_file_watch` re-arms).
        slow.store(false, Ordering::SeqCst);
        let _ = release_tx.send(());
        let got = canon_with(
            path,
            &state,
            budget,
            CANON_CACHE_TTL,
            skip_ttl,
            now + skip_ttl + Duration::from_secs(1),
            make_probe(&probes, &slow),
        );
        assert_eq!(got, PathBuf::from("/resolved/macros/macro.mcr"));
        assert_eq!(probes.load(Ordering::SeqCst), 2);
    }

    /// Successful `canon` results are cached per spelling (one
    /// open/save canonicalises the same spelling repeatedly, a
    /// notify burst the same parent), including the identity
    /// mapping for the already-canonical spelling the
    /// declined-prompt path passes — but only for the short TTL,
    /// so a retargeted symlink is re-probed by the next operation.
    /// A zero budget never probes at all.
    #[test]
    fn canon_caches_within_ttl_and_zero_budget_never_probes() {
        use std::sync::atomic::AtomicUsize;
        let state: Mutex<Option<CanonState>> = Mutex::new(None);
        let probes = Arc::new(AtomicUsize::new(0));
        let path = Path::new("/link/macros/macro.mcr");
        let resolved = PathBuf::from("/real/macros/macro.mcr");
        let now = std::time::Instant::now();
        let make_probe = |probes: &Arc<AtomicUsize>, resolved: &PathBuf| {
            let probes = Arc::clone(probes);
            let resolved = resolved.clone();
            move |_: PathBuf| {
                probes.fetch_add(1, Ordering::SeqCst);
                resolved
            }
        };
        let budget = Duration::from_millis(500);

        assert_eq!(
            canon_with(
                path,
                &state,
                budget,
                CANON_CACHE_TTL,
                CANON_SKIP_TTL,
                now,
                make_probe(&probes, &resolved)
            ),
            resolved
        );
        assert_eq!(
            canon_with(
                path,
                &state,
                budget,
                CANON_CACHE_TTL,
                CANON_SKIP_TTL,
                now + Duration::from_secs(1),
                make_probe(&probes, &resolved)
            ),
            resolved
        );
        // Identity: canonicalising the canonical spelling (the
        // declined-prompt queued path) hits the cache too.
        assert_eq!(
            canon_with(
                &resolved,
                &state,
                budget,
                CANON_CACHE_TTL,
                CANON_SKIP_TTL,
                now + Duration::from_secs(1),
                make_probe(&probes, &resolved)
            ),
            resolved
        );
        assert_eq!(
            probes.load(Ordering::SeqCst),
            1,
            "cached spelling re-probed"
        );

        // Past the TTL the spelling is re-probed.
        assert_eq!(
            canon_with(
                path,
                &state,
                budget,
                CANON_CACHE_TTL,
                CANON_SKIP_TTL,
                now + CANON_CACHE_TTL + Duration::from_secs(1),
                make_probe(&probes, &resolved)
            ),
            resolved
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);

        // Zero budget: lexical fallback, probe untouched.
        let fresh: Mutex<Option<CanonState>> = Mutex::new(None);
        assert_eq!(
            canon_with(
                path,
                &fresh,
                Duration::ZERO,
                CANON_CACHE_TTL,
                CANON_SKIP_TTL,
                now,
                make_probe(&probes, &resolved)
            ),
            path
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2, "zero budget probed");
    }

    /// A watch armed on the lexical-fallback spelling (canonicalise
    /// timed out on a slow share) still matches events reported in
    /// the as-armed spelling, its own save echo is suppressed via
    /// the dual lexical+canonical self-write keys, and a sibling
    /// event under the exact watched parent is not canonicalised
    /// at all (the candidate keeps the unresolved spelling).
    #[cfg(unix)]
    #[test]
    fn lexical_fallback_watch_matches_and_suppresses_echo() {
        let dir = std::env::temp_dir().join(format!("orw-lexical-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let file = real.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // The spelling `canon` would have returned on timeout.
        let watched = link.join("macro.mcr");

        // Sibling under the exact watched parent: candidate is the
        // raw spelling, NOT resolved through the symlink — no
        // filesystem probe per sibling event.
        let sibling = link.join("sibling.mcr");
        assert_eq!(event_candidate(&sibling, &watched), sibling);
        assert_ne!(event_candidate(&sibling, &watched), canon(&sibling));

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let fire =
            |pending: &Mutex<Vec<PathBuf>>,
             self_writes: &Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>>| {
                let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(watched.clone());
                notify_cb(
                    Ok(ev),
                    &watched,
                    None,
                    pending,
                    self_writes,
                    &writing,
                    &AtomicBool::new(false),
                );
            };

        // External change in the as-armed spelling queues.
        fire(&pending, &self_writes);
        assert_eq!(pending.lock().unwrap().as_slice(), [watched.clone()]);
        pending.lock().unwrap().clear();

        // Our own save, stored under both spellings exactly as
        // `begin_self_write` does: the echo is suppressed.
        let bytes = std::fs::read(&file).unwrap();
        {
            let mut writes = self_writes.lock().unwrap();
            let now = std::time::Instant::now();
            writes.insert(watched.clone(), (bytes.clone(), now));
            writes.insert(canon(&file), (bytes, now));
        }
        fire(&pending, &self_writes);
        assert!(
            pending.lock().unwrap().is_empty(),
            "lexical-fallback self-write echo prompted"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An external write landing after the pre-write snapshot
    /// but before our rename (while the replacement is staged
    /// in its tmp sibling, its notify event dropped by the
    /// `writing` window) must not be silently overwritten: the
    /// guarded writer's pre-rename recheck aborts the save, the
    /// external bytes stay on disk, no tmp litter remains, and
    /// the end-of-write recheck queues the reload prompt. The
    /// hook lands the external write deterministically inside
    /// the staging window.
    #[test]
    fn external_write_before_rename_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("orw-prerename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();

        // In-place external write during staging.
        let before = w.begin_self_write(&file, b"DELAY : 2\n");
        let written = write_file_guarded_with_hook(&file, b"DELAY : 2\n", &before, &mut |_| {
            std::fs::write(&file, "DELAY : 9\n").unwrap();
        });
        w.end_self_write(written.is_ok());
        assert!(
            written.is_err(),
            "save over an unseen external write succeeded"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 9\n");
        assert_eq!(w.pending_len(), 1, "aborted save queued no reload prompt");
        let _ = w.take_pending();
        // No staged tmp litter after the abort.
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["macro.mcr"], "abort left tmp litter: {names:?}");

        // Saving again (the deliberate overwrite) now succeeds:
        // the snapshot describes the external bytes. Answering
        // the queued prompt first notes those bytes as declined,
        // as the shell does, so a late duplicate event for them
        // delivered while the next save prepares is suppressed
        // rather than re-prompting after the re-save.
        w.note_known_content(&file, b"DELAY : 9\n");
        let before = w.begin_self_write(&file, b"DELAY : 2\n");
        let written = write_file_guarded(&file, b"DELAY : 2\n", &before);
        w.end_self_write(written.is_ok());
        written.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 2\n");
        assert_eq!(w.pending_len(), 0, "deliberate re-save queued a prompt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other shapes an external change can take inside the
    /// staging window: an atomic rename-over (new inode), a
    /// deletion, and a creation where the snapshot saw no file
    /// (first Save-As target appearing). Each aborts the save
    /// and leaves the external state exactly as found; a plain
    /// first write with no interference still creates the file.
    #[test]
    fn guarded_write_aborts_on_external_rename_delete_and_create() {
        let dir = std::env::temp_dir().join(format!("orw-guarded-shapes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");

        // First write, no interference: creates the file.
        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, b"DELAY : 1\n", &before).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 1\n");

        // External atomic rename-over during staging.
        let before = capture_disk_snapshot(&file);
        let external = dir.join("external.mcr");
        let written = write_file_guarded_with_hook(&file, b"DELAY : 2\n", &before, &mut |_| {
            std::fs::write(&external, "DELAY : 9\n").unwrap();
            std::fs::rename(&external, &file).unwrap();
        });
        assert!(
            written.is_err(),
            "rename-over during staging was overwritten"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 9\n");

        // External deletion during staging: the save must not
        // silently resurrect over the deletion unseen.
        let before = capture_disk_snapshot(&file);
        let written = write_file_guarded_with_hook(&file, b"DELAY : 2\n", &before, &mut |_| {
            std::fs::remove_file(&file).unwrap();
        });
        assert!(written.is_err(), "deletion during staging was overwritten");
        assert!(!file.exists(), "aborted save recreated the deleted file");

        // External creation where the snapshot saw no file.
        let before = capture_disk_snapshot(&file);
        let written = write_file_guarded_with_hook(&file, b"DELAY : 2\n", &before, &mut |_| {
            std::fs::write(&file, "DELAY : 9\n").unwrap();
        });
        assert!(written.is_err(), "creation during staging was overwritten");
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 9\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Guarded staging preserves the engine writer's visible
    /// semantics: a symlinked path stays a symlink and the write
    /// lands on its target, an existing file's permissions carry
    /// over, and a symlink retargeted during staging aborts
    /// instead of writing into the new target unseen.
    #[cfg(unix)]
    #[test]
    fn guarded_write_preserves_symlink_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orw-guarded-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.mcr");
        std::fs::write(&target, "DELAY : 1\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let before = capture_disk_snapshot(&link);
        write_file_guarded(&link, b"DELAY : 2\n", &before).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "save replaced the symlink with a regular file"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"DELAY : 2\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600,
            "existing permissions not carried over"
        );

        // Retarget during staging: abort, neither target touched.
        let other = dir.join("other.mcr");
        std::fs::write(&other, "DELAY : 7\n").unwrap();
        let before = capture_disk_snapshot(&link);
        let written = write_file_guarded_with_hook(&link, b"DELAY : 3\n", &before, &mut |_| {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&other, &link).unwrap();
        });
        assert!(
            written.is_err(),
            "retarget during staging was written through"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"DELAY : 2\n");
        assert_eq!(std::fs::read(&other).unwrap(), b"DELAY : 7\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Child half of
    /// [`guarded_write_fresh_file_survives_extreme_umask`]:
    /// runs only when the parent test re-execs this binary with
    /// the target path and umask in the environment (umask is
    /// process-wide, so setting it in-process would race the
    /// parallel tests). Without the environment it is a no-op.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_guarded_fresh_child() {
        let (Ok(path), Ok(mask)) = (
            std::env::var("OMR_GUARDED_FRESH_UMASK_CHILD_PATH"),
            std::env::var("OMR_GUARDED_FRESH_UMASK_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        let path = Path::new(&path);
        let before = capture_disk_snapshot(path);
        write_file_guarded(path, b"DELAY : 1\n", &before).unwrap();
    }

    /// A first guarded save stages its tmp at `0666 & umask`,
    /// so under an extreme umask (`0777`, or `0277` stripping
    /// owner write) the landed macro was minted `0000`/`0400`
    /// — saved successfully, but not reopenable or re-savable
    /// by its owner. Owner read/write must be restored on the
    /// freshly created file, while the group/other bits the
    /// umask allowed stay exactly as they are (a typical
    /// `0022` first save still lands `0644`).
    #[cfg(unix)]
    #[test]
    fn guarded_write_fresh_file_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("orw-guarded-fresh-umask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (mask, want) in [(0o777u32, 0o600u32), (0o277, 0o600), (0o022, 0o644)] {
            let path = dir.join(format!("fresh-{mask:o}.mcr"));
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "file_watch::tests::extreme_umask_guarded_fresh_child",
                    "--nocapture",
                ])
                .env("OMR_GUARDED_FRESH_UMASK_CHILD_PATH", &path)
                .env("OMR_GUARDED_FRESH_UMASK_CHILD_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "first guarded save under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"DELAY : 1\n");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                want,
                "fresh guarded file mode under umask {mask:o}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Shapes whose commit is not a rename keep the engine
    /// writer's semantics via delegation: a hard-linked file is
    /// written in place (both links see the save, same inode)
    /// and a read-only file errors instead of being replaced
    /// through the writable directory.
    #[cfg(unix)]
    #[test]
    fn guarded_write_delegates_hardlink_and_readonly() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("orw-guarded-delegate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let alias = dir.join("alias.mcr");
        std::fs::hard_link(&file, &alias).unwrap();
        let ino = std::fs::metadata(&file).unwrap().ino();

        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, b"DELAY : 2\n", &before).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().ino(),
            ino,
            "hard link inode swapped"
        );
        assert_eq!(std::fs::read(&alias).unwrap(), b"DELAY : 2\n");

        std::fs::remove_file(&alias).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let before = capture_disk_snapshot(&file);
        assert!(
            write_file_guarded(&file, b"DELAY : 3\n", &before).is_err(),
            "read-only file was replaced through the directory"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 2\n");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An external write landing DURING a delegated in-place
    /// write (hard-linked shape: no rename commit, the file is
    /// overwritten chunk by chunk) must not be silently
    /// overwritten either: the pre-delegation recheck has
    /// already passed, its notify event is dropped by the
    /// `writing` window, and an end-of-write recheck would see
    /// exactly our bytes. The verified in-place writer detects
    /// the change at the next chunk, aborts with the document
    /// still dirty, leaves the external bytes beyond the chunk
    /// already written untouched, and the end-of-write recheck
    /// queues the reload prompt. The hook lands the external
    /// write deterministically after the first chunk.
    #[cfg(unix)]
    #[test]
    fn external_write_during_in_place_write_is_not_overwritten() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("orw-inplace-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, vec![b'1'; 4096]).unwrap();
        let alias = dir.join("alias.mcr");
        std::fs::hard_link(&file, &alias).unwrap();
        let ino = std::fs::metadata(&file).unwrap().ino();
        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();

        let before = w.begin_self_write(&file, &vec![b'2'; 4096]);
        let written =
            write_file_guarded_with_hook(&file, &vec![b'2'; 4096], &before, &mut |phase| {
                if phase == GuardedWritePhase::InPlaceChunk(0) {
                    std::fs::write(&file, vec![b'9'; 4096]).unwrap();
                }
            });
        w.end_self_write(written.is_ok());
        assert!(
            written.is_err(),
            "save over an unseen external in-place write succeeded"
        );
        let disk = std::fs::read(&file).unwrap();
        assert!(
            disk[512..].iter().all(|&b| b == b'9'),
            "external bytes beyond the first chunk were overwritten"
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().ino(),
            ino,
            "hard link inode swapped"
        );
        assert_eq!(std::fs::read(&alias).unwrap(), disk);
        assert_eq!(w.pending_len(), 1, "aborted save queued no reload prompt");
        let _ = w.take_pending();

        // Saving again (the deliberate overwrite) now succeeds
        // in place with no prompt: the snapshot describes the
        // current disk content, noted as declined when the
        // queued prompt was answered (as the shell does) so a
        // late duplicate event during the next save's
        // preparation does not re-prompt.
        w.note_known_content(&file, &disk);
        let before = w.begin_self_write(&file, &vec![b'2'; 4096]);
        let written = write_file_guarded(&file, &vec![b'2'; 4096], &before);
        w.end_self_write(written.is_ok());
        written.unwrap();
        assert_eq!(std::fs::read(&alias).unwrap(), vec![b'2'; 4096]);
        assert_eq!(w.pending_len(), 0, "deliberate re-save queued a prompt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The verified in-place writer's growth and shrink orders
    /// detect an external write landing mid-save too: during
    /// the growth tail (the length no longer matches the
    /// expected intermediate length) and during the prefix
    /// overwrite of a shrink (the next chunk no longer holds
    /// the snapshot bytes, so the truncation never discards
    /// the external tail unseen). Uninterrupted growth and
    /// shrink through the same hard-linked shape still land
    /// exactly.
    #[cfg(unix)]
    #[test]
    fn external_write_during_in_place_growth_and_shrink_aborts() {
        let dir = std::env::temp_dir().join(format!("orw-inplace-gs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        let alias = dir.join("alias.mcr");

        // Growth with an external write after the first tail
        // chunk: abort, external bytes intact.
        std::fs::write(&file, vec![b'1'; 4096]).unwrap();
        std::fs::hard_link(&file, &alias).unwrap();
        let before = capture_disk_snapshot(&file);
        let written =
            write_file_guarded_with_hook(&file, &vec![b'2'; 8192], &before, &mut |phase| {
                if phase == GuardedWritePhase::InPlaceChunk(0) {
                    std::fs::write(&file, vec![b'9'; 4096]).unwrap();
                }
            });
        assert!(written.is_err(), "growth over external write succeeded");
        assert_eq!(std::fs::read(&file).unwrap(), vec![b'9'; 4096]);

        // Uninterrupted growth lands exactly, through both links.
        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, &vec![b'2'; 8192], &before).unwrap();
        assert_eq!(std::fs::read(&alias).unwrap(), vec![b'2'; 8192]);

        // Shrink with an external write after the first prefix
        // chunk: abort before the truncation, external bytes
        // beyond the first chunk intact.
        let before = capture_disk_snapshot(&file);
        let written =
            write_file_guarded_with_hook(&file, &vec![b'3'; 1024], &before, &mut |phase| {
                if phase == GuardedWritePhase::InPlaceChunk(0) {
                    std::fs::write(&file, vec![b'9'; 8192]).unwrap();
                }
            });
        assert!(written.is_err(), "shrink over external write succeeded");
        let disk = std::fs::read(&file).unwrap();
        assert_eq!(disk.len(), 8192, "aborted shrink truncated the file");
        assert!(
            disk[512..].iter().all(|&b| b == b'9'),
            "external bytes beyond the first chunk were overwritten"
        );

        // Uninterrupted shrink lands exactly.
        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, &vec![b'3'; 1024], &before).unwrap();
        assert_eq!(std::fs::read(&alias).unwrap(), vec![b'3'; 1024]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The delegated write's post-check: a file replaced by an
    /// external rename-over after the snapshot (same bytes, new
    /// inode — the shape an external save landing between the
    /// pre-delegation recheck and the engine opening the file
    /// takes, after which the delegation overwrites it and the
    /// end-of-write recheck sees exactly our bytes) is reported
    /// as an aborted save instead of success. The untouched
    /// file passes.
    #[cfg(unix)]
    #[test]
    fn delegated_write_post_check_catches_replaced_file() {
        let dir = std::env::temp_dir().join(format!("orw-delegated-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, vec![b'2'; 4096]).unwrap();
        let before = capture_disk_snapshot(&file);
        verify_delegated_write(&file, &file, &vec![b'2'; 4096], &before).unwrap();

        let external = dir.join("external.mcr");
        std::fs::write(&external, vec![b'2'; 4096]).unwrap();
        std::fs::rename(&external, &file).unwrap();
        assert!(
            verify_delegated_write(&file, &file, &vec![b'2'; 4096], &before).is_err(),
            "replaced file passed the delegated post-check"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A present file past the macro cap cannot be byte-snapshot
    /// (the bounded read refuses it), so the recheck compares
    /// its fingerprint: an unchanged oversize file still saves
    /// over it (no spurious abort), and an external change to
    /// it during staging aborts.
    #[test]
    fn guarded_write_oversize_snapshot_uses_fingerprint() {
        let dir = std::env::temp_dir().join(format!("orw-guarded-oversize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        let oversize = openrecorder_engine::mcr::MAX_MACRO_FILE_BYTES + 1;
        let make_oversize = |len: u64| {
            std::fs::File::create(&file).unwrap().set_len(len).unwrap();
        };

        make_oversize(oversize);
        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, b"DELAY : 1\n", &before).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 1\n");

        make_oversize(oversize);
        let before = capture_disk_snapshot(&file);
        let written = write_file_guarded_with_hook(&file, b"DELAY : 2\n", &before, &mut |_| {
            make_oversize(oversize + 1);
        });
        assert!(written.is_err(), "oversize external change was overwritten");
        assert_eq!(std::fs::metadata(&file).unwrap().len(), oversize + 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `writing` window drops notify events, so everything
    /// inside it must be covered by the pre-write snapshot or the
    /// end-of-write recheck. An external write landing just after
    /// the window opens — while `begin_self_write` is still
    /// canonicalising (bounded, but up to the canon budget on a
    /// slow share) and snapshot-reading — must not be absorbed
    /// into that snapshot: its event is dropped, the guarded
    /// writer then sees a matching before-state and renames over
    /// a change nobody saw, and no prompt ever queues.
    #[test]
    fn external_write_as_self_write_window_opens_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("orw-window-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();

        let before = w.begin_self_write_with_hook(&file, b"DELAY : 2\n", None, &mut || {
            std::fs::write(&file, "DELAY : 9\n").unwrap();
        });
        let written = write_file_guarded(&file, b"DELAY : 2\n", &before);
        w.end_self_write(written.is_ok());
        assert!(
            written.is_err(),
            "save over an external write absorbed into the snapshot succeeded"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 9\n");
        assert_eq!(w.pending_len(), 1, "aborted save queued no reload prompt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mirror image at the tail of the window: an external write
    /// landing after the end-of-write recheck has read the disk
    /// but before the window closes has its event dropped, and
    /// the recheck already passed — no prompt queues and the
    /// next save's snapshot absorbs the external bytes. The hook
    /// lands the write and delivers its event synchronously in
    /// that tail; the queue length is captured inside the hook
    /// so a late real watcher event cannot mask the drop.
    #[test]
    fn external_write_as_self_write_window_closes_still_prompts() {
        let dir = std::env::temp_dir().join(format!("orw-window-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("macro.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();
        let w = FileWatch::watch(&file).expect("watcher");
        let _ = w.take_pending();

        w.begin_self_write(&file, b"DELAY : 2\n");
        std::fs::write(&file, "DELAY : 2\n").unwrap();
        let queued_in_window = std::cell::Cell::new(usize::MAX);
        w.end_self_write_with_hook(true, &mut || {
            std::fs::write(&file, "DELAY : 9\n").unwrap();
            let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(canon(&file));
            notify_cb(
                Ok(ev),
                w.watched_path(),
                None,
                &w.pending,
                &w.self_writes,
                &w.writing,
                &w.dead,
            );
            queued_in_window.set(w.pending_len());
        });
        assert_eq!(
            queued_in_window.get(),
            1,
            "external write in the tail of the self-write window was dropped"
        );
        assert_eq!(w.pending_len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One queued prompt per watched file, whatever spelling each
    /// notice carried: the end-of-write recheck queues the
    /// canonical key, a rescan queues the watched spelling, and a
    /// `Changed` event queues the parent-canonicalised candidate
    /// (final component unresolved) — through a symlinked final
    /// component those spellings differ, and exact-match
    /// coalescing showed the identical prompt twice.
    #[cfg(unix)]
    #[test]
    fn queue_pending_coalesces_spellings_of_same_file() {
        let dir = std::env::temp_dir().join(format!("orw-queue-spelling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.mcr");
        std::fs::write(&target, "DELAY : 1\n").unwrap();
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let other = dir.join("other.mcr");
        std::fs::write(&other, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        queue_pending(&pending, canon(&link));
        queue_pending(&pending, link.clone());
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "same file under canonical and link spellings queued twice"
        );
        queue_pending(&pending, canon(&other));
        assert_eq!(
            pending.lock().unwrap().len(),
            2,
            "a different file was coalesced away"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A legal destination name near the component limit (250
    /// bytes here) leaves no room for the staged tmp sibling's
    /// `.tmp.<pid>.<counter>.<nanos>` suffix, so staging used to
    /// fail with a name-too-long error and the macro could not
    /// be saved at all — neither over an existing file nor as a
    /// first Save-As. The save must still land, with no tmp
    /// litter left behind.
    #[cfg(unix)]
    #[test]
    fn guarded_write_saves_a_near_limit_file_name() {
        let dir = std::env::temp_dir().join(format!("orw-long-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{}.mcr", "a".repeat(246)));
        assert_eq!(file.file_name().unwrap().len(), 250);

        // First Save-As: no existing file to fall back on.
        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, b"DELAY : 1\n", &before).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 1\n");

        // Saving over the existing long-named file.
        let before = capture_disk_snapshot(&file);
        write_file_guarded(&file, b"DELAY : 2\n", &before).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"DELAY : 2\n");

        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "save left tmp litter: {names:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The near-limit short staging name must carry the
    /// destination's name hash (the engine writer's
    /// `.omr-save.<hash>.tmp.…` shape): under a plain fixed
    /// base the per-destination orphan sweep could not
    /// attribute a crash orphan to the destination being
    /// written again, so it was never reclaimed — and two
    /// near-limit destinations in one directory shared one
    /// staging base. Capture the real staging names mid-save,
    /// then prove the sweep reclaims a stale orphan minted
    /// under one destination's base and leaves the other's,
    /// and that an aborted save removes its short staging
    /// file instead of littering it.
    #[cfg(unix)]
    #[test]
    fn guarded_write_short_staging_orphan_is_swept_per_destination() {
        let dir = std::env::temp_dir().join(format!("orw-long-name-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file_a = dir.join(format!("{}.mcr", "a".repeat(246)));
        let file_b = dir.join(format!("{}.mcr", "b".repeat(246)));

        // Save each destination, capturing the staging file
        // name present in the directory at the recheck seam.
        let staging_base = |file: &Path| -> String {
            let before = capture_disk_snapshot(file);
            let mut seen: Vec<String> = Vec::new();
            write_file_guarded_with_hook(file, b"DELAY : 1\n", &before, &mut |phase| {
                if phase == GuardedWritePhase::BeforeRecheck {
                    seen = std::fs::read_dir(&dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                        .filter(|name| name.contains(".tmp."))
                        .collect();
                }
            })
            .unwrap();
            assert_eq!(seen.len(), 1, "one staging file mid-save: {seen:?}");
            let name = seen.pop().unwrap();
            let (base, suffix) = name.split_once(".tmp.").unwrap();
            assert!(
                suffix.starts_with(&format!("{}.", std::process::id())),
                "staging suffix carries the writer pid: {name}"
            );
            let hash = base
                .strip_prefix(".omr-save.")
                .unwrap_or_else(|| panic!("short staging base carries a hash: {name}"));
            assert_eq!(hash.len(), 16, "16-hex destination hash: {name}");
            assert!(
                hash.bytes().all(|b| b.is_ascii_hexdigit()),
                "destination hash is hex: {name}"
            );
            base.to_string()
        };
        let base_a = staging_base(&file_a);
        let base_b = staging_base(&file_b);
        assert_ne!(
            base_a, base_b,
            "two near-limit destinations share a staging base"
        );

        // Plant a stale crash orphan under each captured base:
        // dead writer pid, name stamp and mtime both hours old.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let two_hours: u128 = 2 * 3_600_000_000_000;
        let plant = |base: &str| -> PathBuf {
            let orphan = dir.join(format!(
                "{base}.tmp.{dead_pid}.1a.{}",
                now_nanos - two_hours
            ));
            std::fs::write(&orphan, "x").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&orphan)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_nanos((now_nanos - two_hours) as u64),
                )
                .unwrap();
            orphan
        };
        let orphan_a = plant(&base_a);
        let orphan_b = plant(&base_b);
        assert_eq!(
            openrecorder_engine::sweep_orphan_tmp_files_for(&file_a, now_nanos),
            1,
            "the sweep reclaims this destination's short-staging orphan"
        );
        assert!(!orphan_a.exists(), "own short-staging orphan swept");
        assert!(
            orphan_b.exists(),
            "another destination's short-staging orphan is left alone"
        );

        // An external write landing during short staging aborts
        // the save and removes the staging file.
        let before = capture_disk_snapshot(&file_a);
        let aborted =
            write_file_guarded_with_hook(&file_a, b"DELAY : 2\n", &before, &mut |phase| {
                if phase == GuardedWritePhase::BeforeRecheck {
                    std::fs::write(&file_a, b"external\n").unwrap();
                }
            });
        assert!(aborted.is_err(), "external write during staging aborts");
        assert_eq!(std::fs::read(&file_a).unwrap(), b"external\n");
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let mut expected = vec![
            file_a.file_name().unwrap().to_string_lossy().into_owned(),
            file_b.file_name().unwrap().to_string_lossy().into_owned(),
            orphan_b.file_name().unwrap().to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(names, expected, "aborted save left staging litter");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The save-abort error is shown verbatim in the Error
    /// dialog, so a crafted file name must not forge extra
    /// dialog lines or hand it an unbounded body: the path
    /// renders as the same single bounded escaped line the
    /// drop notices use.
    #[test]
    fn external_change_error_escapes_and_bounds_the_path() {
        let evil = Path::new("/tmp/evil\nSave succeeded\r\t\u{1b}\u{202e}x.mcr");
        let message = external_change_error(evil).to_string();
        assert_eq!(message.lines().count(), 1, "{message:?}");
        assert!(
            message.contains("evil\\nSave succeeded\\r\\t\\u{1b}\\u{202e}x.mcr"),
            "{message:?}"
        );
        let long = PathBuf::from(format!("/tmp/{}tail.mcr", "a".repeat(1000)));
        let message = external_change_error(&long).to_string();
        assert!(message.chars().count() <= 384 + 96, "{message:?}");
        assert!(message.contains('\u{2026}'), "{message:?}");
        assert!(message.contains("tail.mcr"), "{message:?}");
    }

    /// A macro opened through a symlink: retargeting the link
    /// changes what the open path names without touching the
    /// canonical target, so watching only the target never
    /// prompted and the next save silently overwrote the newly
    /// named file. Both retarget shapes must queue — unlink +
    /// symlink (`ln -sf`, a bare `Create`) and rename-over.
    /// Arming goes through the canonical path, like the
    /// open/save caller, so the alias must be recovered from
    /// the `canon` registry.
    #[cfg(unix)]
    #[test]
    fn watch_reports_symlink_retarget_of_opened_path() {
        let dir = std::env::temp_dir().join(format!("orw-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target_dir = dir.join("targets");
        let link_dir = dir.join("links");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();
        let one = target_dir.join("one.mcr");
        let two = target_dir.join("two.mcr");
        std::fs::write(&one, "DELAY : 1\n").unwrap();
        std::fs::write(&two, "DELAY : 2\n").unwrap();
        let link = link_dir.join("macro.mcr");
        std::os::unix::fs::symlink(&one, &link).unwrap();

        // Caller shape: canonicalise first, then arm.
        let w = FileWatch::watch(&canon(&link)).expect("watcher");
        assert_eq!(w.alias.as_deref(), Some(lexical(&link).as_path()));
        let _ = w.take_pending();

        // Unlink + symlink retarget: only a Create for the link.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&two, &link).unwrap();
        assert!(
            !wait_pending(&w, Duration::from_secs(5)).is_empty(),
            "unlink+symlink retarget never queued a prompt"
        );
        let _ = drain_until_quiet(&w, Duration::from_millis(500), Duration::from_secs(5));

        // Rename-over retarget back to the first target.
        let tmp_link = link_dir.join("macro.mcr.new");
        std::os::unix::fs::symlink(&one, &tmp_link).unwrap();
        std::fs::rename(&tmp_link, &link).unwrap();
        assert!(
            !wait_pending(&w, Duration::from_secs(5)).is_empty(),
            "rename-over retarget never queued a prompt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Delete + recreate of the watched file itself queues via
    /// `Create` (hard-link recreation raises no `Modify`), while
    /// a sibling creation still does not.
    #[test]
    fn notify_cb_create_of_watched_file_queues() {
        use notify::event::CreateKind;
        let dir = std::env::temp_dir().join(format!("orw-create-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("recreated.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let pending: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let self_writes: Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>> =
            Mutex::new(HashMap::new());
        let writing = AtomicBool::new(false);
        let watched = canon(&file);
        let fire_create = |path: PathBuf| {
            notify_cb(
                Ok(notify::Event::new(EventKind::Create(CreateKind::File)).add_path(path)),
                &watched,
                None,
                &pending,
                &self_writes,
                &writing,
                &AtomicBool::new(false),
            );
        };
        fire_create(dir.join("sibling.mcr"));
        assert!(
            pending.lock().unwrap().is_empty(),
            "sibling create queued a prompt"
        );
        fire_create(canon(&file));
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "recreate of the watched file did not queue"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
