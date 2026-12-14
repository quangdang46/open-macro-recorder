//! `.mcr` file watcher — `InitFileSystemWatcher`
//!.
//!
//! - Armed by `LoadFile(insert: false)` and `SaveAS`/`SaveFile` — i.e.
//!   only for a real on-disk path; "Untitled" never arms it, and `New`
//!   deliberately does NOT disarm (the specified watcher keeps pointing at the
//!   last real file, so its prompt can still fire afterwards).
//! - `Changed` events queue a reload prompt; the shell tick drains the
//!   queue and shows `"The macro was changed by another program.
//!   Reload?"` (title `"Reload"`, Yes/No). Yes reloads the *current*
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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecursiveMode, Watcher};

/// Canonicalize so watcher event paths, `begin_self_write` keys and the
/// `watched_path` comparison all agree — macOS `/tmp`, `/var` are
/// symlinks and `notify` reports resolved paths. When the file itself
/// does not exist yet (first Save-As), canonicalize the PARENT — which
/// does exist — and re-append the file name, so the self-write key
/// still matches the resolved path `notify` will report for the echo.
/// `pub(crate)` so `AppState::sync_file_watch` resolves candidate paths
/// with the exact same rules before comparing against `watched_path`.
pub(crate) fn canon(path: &Path) -> PathBuf {
    // Absolutize FIRST: `notify` reports absolute paths, so a bare
    // relative input must not slip through the raw-path fallback arms
    // below as a relative key — self-write suppression lookups and the
    // `watched_path` comparison would silently miss. `absolute` only
    // prepends the cwd (no `.`/`..`/symlink resolution); the
    // canonicalize calls below handle that. All current callers pass
    // absolute paths, so this only hardens the latent gap.
    let path = &std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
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

/// How long a self-write suppression entry stays valid — echoes arrive
/// within milliseconds; anything older is treated as external.
const SELF_WRITE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Owns the `notify` watcher plus the queues shared with the UI thread.
pub struct FileWatch {
    /// Keeps the OS watch alive; events flow through `pending`.
    _watcher: notify::RecommendedWatcher,
    /// Canonical paths with unhandled `Changed` events, in order.
    pending: Arc<Mutex<Vec<PathBuf>>>,
    /// Canonical path -> (bytes of our last write, write time); a
    /// `Changed` event is our own echo while the file still holds
    /// exactly those bytes. Entries expire — an external program that
    /// later writes byte-identical content must still prompt (C# would).
    self_writes: Arc<Mutex<HashMap<PathBuf, (Vec<u8>, std::time::Instant)>>>,
    /// `EnableRaisingEvents = false` window — true while our write runs.
    writing: Arc<AtomicBool>,
    /// Set when the notify backend reports an error (inotify watch
    /// limit/queue overflow, watched directory removed, …): the OS
    /// watch is gone or unreliable, so the next `sync_file_watch`
    /// (Open/Save) must re-arm instead of keeping this watcher just
    /// because it points at the same path.
    dead: Arc<AtomicBool>,
    /// The file currently being watched (for tests/diagnostics).
    watched: PathBuf,
}

/// notify watcher body — extracted so `watch` can wrap it in
/// `catch_unwind` (the callback may run on FSEvents' C-callback
/// thread). Mirrors `MainForm.InitFileSystemWatcher` subscribing
/// ONLY `Changed`: Created/Deleted produce no prompt. Within Modify,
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
    file_name: &std::ffi::OsStr,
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
                eprintln!(
                    "openrecorder: file watcher error ({e}); \
                     external-change prompts paused until the next open/save"
                );
            }
            return;
        }
    };
    if !matches!(
        event.kind,
        EventKind::Modify(
            ModifyKind::Data(_)
                | ModifyKind::Any
                | ModifyKind::Other
                | ModifyKind::Name(RenameMode::To | RenameMode::Any)
        )
    ) {
        return;
    }
    // `EnableRaisingEvents = false` around `SaveFile`: events
    // observed while our write is in flight are dropped.
    if writing.load(Ordering::SeqCst) {
        return;
    }
    for p in event.paths {
        // Only react to the watched file itself (the watcher
        // covers the whole directory, like FSW's Filter).
        if p.file_name() != Some(file_name) {
            continue;
        }
        // Drop our own save echo: the file's bytes still equal
        // what we wrote. An external write — even one landing
        // between our write and this event — changes the bytes
        // and therefore always prompts.
        let is_self_write = {
            let writes = self_writes.lock().unwrap_or_else(|e| e.into_inner());
            let stored = writes
                .get(&p)
                .or_else(|| writes.get(&canon(&p)))
                .filter(|(_, at)| at.elapsed() < SELF_WRITE_TTL);
            match stored {
                Some((bytes, _)) => std::fs::read(&p).map(|cur| cur == *bytes).unwrap_or(false),
                None => false,
            }
        };
        if is_self_write {
            continue;
        }
        // `FileSystemWatcher.Changed` raises one modal
        // per event with NO debounce — queue every event.
        pending.lock().unwrap_or_else(|e| e.into_inner()).push(p);
    }
}

/// Whether `sync_file_watch` must (re)arm for `target`: no watcher
/// yet (including a previous arm that failed — the next Open/Save
/// retries), a watcher on a different file, or a watcher whose
/// backend died. A live watcher on the same file is kept.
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
        let path = &canon(path);
        let parent = path.parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        let file_name = path.file_name()?.to_os_string();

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
                    &file_name,
                    &pending_cb,
                    &self_writes_cb,
                    &writing_cb,
                    &dead_cb,
                )
            }));
        })
        .map_err(|e| {
            eprintln!(
                "openrecorder: cannot create file watcher for {}: {e}; \
                 external-change prompts paused until the next open/save",
                path.display()
            )
        })
        .ok()?;
        watcher
            .watch(parent, RecursiveMode::NonRecursive)
            .map_err(|e| {
                eprintln!(
                    "openrecorder: cannot watch {}: {e}; \
                     external-change prompts paused until the next open/save",
                    parent.display()
                )
            })
            .ok()?;
        Some(Self {
            _watcher: watcher,
            pending,
            self_writes,
            writing,
            dead,
            watched: path.to_path_buf(),
        })
    }

    /// Arm self-write suppression — call BEFORE writing `path` with
    /// `content`, and pair with [`FileWatch::end_self_write`] after the
    /// write attempt (success or failure). Events during the write are
    /// dropped (`EnableRaisingEvents = false`); the post-write echo is
    /// dropped while the file still holds exactly `content`.
    pub fn begin_self_write(&self, path: &Path, content: &[u8]) {
        // `writing` first: a notify event landing between the two stores
        // must see the drop flag, not a self_writes entry whose bytes
        // don't match the not-yet-written file (spurious reload prompt).
        self.writing.store(true, Ordering::SeqCst);
        self.self_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(canon(path), (content.to_vec(), std::time::Instant::now()));
    }

    /// Re-arm event delivery after [`FileWatch::begin_self_write`].
    pub fn end_self_write(&self) {
        self.writing.store(false, Ordering::SeqCst);
    }

    /// Drain queued change events (called from the shell tick).
    pub fn take_pending(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Whether the backend reported an error after arming — the
    /// watch can no longer be trusted to deliver.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub fn watched_path(&self) -> &Path {
        &self.watched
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
        w.end_self_write();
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
        w.end_self_write();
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
        // path — `b.mcr` events are filtered out by file_name inside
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
        w.end_self_write();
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
        let file_name = file.file_name().unwrap();
        let fire = |mode: RenameMode, paths: Vec<PathBuf>| {
            let mut ev = notify::Event::new(EventKind::Modify(ModifyKind::Name(mode)));
            for p in paths {
                ev = ev.add_path(p);
            }
            notify_cb(
                Ok(ev),
                file_name,
                &pending,
                &self_writes,
                &writing,
                &AtomicBool::new(false),
            );
        };

        fire(RenameMode::To, vec![canon(&file)]);
        fire(RenameMode::Any, vec![canon(&file)]);
        assert_eq!(
            pending.lock().unwrap().len(),
            2,
            "rename-over (To/Any) must queue"
        );

        fire(RenameMode::From, vec![canon(&file)]);
        fire(
            RenameMode::Both,
            vec![canon(&file), dir.join("elsewhere.mcr")],
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            2,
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
        let file_name = file.file_name().unwrap();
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
            file_name,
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
            file_name,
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
        // before the echo) -> must fire.
        std::fs::write(&file, "DELAY : 9\n").unwrap();
        self_writes
            .lock()
            .unwrap()
            .insert(canon(&file), (bytes, std::time::Instant::now()));
        notify_cb(
            Ok(event()),
            file_name,
            &pending,
            &self_writes,
            &writing,
            &AtomicBool::new(false),
        );
        assert_eq!(
            pending.lock().unwrap().len(),
            2,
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
            std::ffi::OsStr::new("macro.mcr"),
            &pending,
            &self_writes,
            &writing,
            &dead,
        );
        assert!(dead.load(Ordering::SeqCst), "backend error not recorded");
        assert!(pending.lock().unwrap().is_empty());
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
}
