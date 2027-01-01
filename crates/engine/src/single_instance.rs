//! Single-instance enforcement and second-instance file forwarding.
//!
//! behaviour compatibility:
//! - The specified behaviour holds a named mutex for the process lifetime:
//!   `{F30BEA7B-EE07-4E01-BEED-7EBFE1A40097}` for the recorder and
//!   `{41758B52-13C1-49F8-A5E7-BEF3D74BAFC0}` for the launcher. A second
//!   launch cannot take the mutex, writes the `.mcr` argument (or `""`) to
//!   the `LastOpenFile` registry value under
//!   `HKCU\Software\OpenMacroRecorder`, broadcasts `WM_SHOWME` via
//!   `PostMessage(HWND_BROADCAST)`, and exits 0.
//! - The running instance's `ShowMe()` un-minimises, flickers topmost to
//!   the foreground, reads `LastOpenFile`, and loads it when non-empty
//!   (after the `"Are you sure? Changes are not saved!"` confirm when
//!   dirty). The value is cleared at startup.
//!
//! internal notes (cross-platform port, see docs/internal design notes):
//! - On **Windows** the specified behaviour protocol is reproduced verbatim
//!   (internal design notes E3 / bead ujr): the guard holds the SAME named
//!   mutex the reference binaries use (`CreateMutexW` + `WaitForSingleObject(0)`)
//!   so a co-installed `MacroRecorder.exe`/`MacroLauncher.exe` and this
//!   port see each other, a second instance writes `LastOpenFile` to
//!   `HKCU\Software\OpenMacroRecorder` and broadcasts the registered
//!   `WM_SHOWME`/`WM_SHOWME2` message via `PostMessage(HWND_BROADCAST)`,
//!   and the first instance receives it on a hidden top-level window
//!   whose `WndProc` mirrors `MainForm.WndProc`. The fd-lock file is
//!   still taken on Windows so earlier builds predating the mutex (which
//!   only hold the file lock) are still detected.
//! - On **macOS/Linux** (and as the Windows TCP fallback): mutex ->
//!   advisory file lock at
//!   `<config dir>/OpenMacroRecorder/<kind>.instance.lock`, plus a
//!   flock on the sibling `<kind>.instance.lock.d` directory so
//!   deleting + recreating the lock file cannot admit a second
//!   instance. Like the
//!   named mutex the lock is released automatically when the process
//!   dies, so a crashed instance never leaves a stale lock. It is NOT
//!   interoperable with the reference Windows binary's mutex.
//! - `LastOpenFile` registry value + `WM_SHOWME` broadcast -> a localhost
//!   TCP handshake on a fixed port derived from the mutex name AND the
//!   platform config dir (per-user, per-config-context; OS-user scope
//!   when no config dir resolves) — so a second user's launch can
//!   never forward into another user's recorder (AC24 cross-session
//!   leak, fixed 2026-12-11; the legacy mutex-name-only build is still
//!   tried as a forward-only fallback while an old build is running).
//!   The payload is a small line-based [`ShowMeRequest`]; the first instance
//!   runs [`InstanceServer`] on a background thread and dispatches each
//!   request to a UI callback (un-minimise/foreground + load file;
//!   a forwarded `/sched` also opens the scheduler — on Windows the
//!   broadcast fallback carries it in a sibling hand-off value, see
//!   `write_last_open_scheduler`).
//!   Windows `RegisterWindowMessage`/`PostMessage` cannot be reproduced
//!   portably from Rust, so the socket is the documented equivalent —
//!   on Windows it remains as the Rust<->Rust fast path (and for older
//!   earlier builds), while the broadcast path carries specified<->port
//!   traffic.
//! - Headless `--play` playback takes a SEPARATE, port-only lock
//!   ([`SingleInstanceGuard::try_acquire_playback`]) — see its docs.
//!   C# has no `--play` mode, so there is no specified mutex to reuse;
//!   the lock is file-only and never blocks the UI instance.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fd_lock::RwLock;

use crate::settings_store::{config_dir, ensure_config_dir};

/// Specified recorder mutex name (`Program._mutex` / `Program.Main`).
pub const RECORDER_MUTEX_NAME: &str = "{F30BEA7B-EE07-4E01-BEED-7EBFE1A40097}";
/// Specified launcher mutex name (the reference design `MacroLauncher`).
pub const LAUNCHER_MUTEX_NAME: &str = "{41758B52-13C1-49F8-A5E7-BEF3D74BAFC0}";

/// Which specified binary the guard protects. Recorder and launcher use
/// different mutexes in C#, so they may run simultaneously.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstanceKind {
    Recorder,
    Launcher,
}

impl InstanceKind {
    /// The specified behaviour .NET mutex name for this instance kind.
    pub fn mutex_name(self) -> &'static str {
        match self {
            InstanceKind::Recorder => RECORDER_MUTEX_NAME,
            InstanceKind::Launcher => LAUNCHER_MUTEX_NAME,
        }
    }

    fn lock_file_name(self) -> &'static str {
        match self {
            InstanceKind::Recorder => "recorder.instance.lock",
            InstanceKind::Launcher => "launcher.instance.lock",
        }
    }
}

/// Failure modes of [`SingleInstanceGuard::try_acquire`].
#[derive(Debug)]
pub enum AcquireError {
    /// Another live process holds the instance lock.
    AlreadyRunning,
    /// The lock file could not be opened or locked (I/O error).
    Io(io::Error),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireError::AlreadyRunning => write!(f, "another instance is already running"),
            AcquireError::Io(e) => write!(f, "instance lock I/O error: {e}"),
        }
    }
}

impl std::error::Error for AcquireError {}

impl From<io::Error> for AcquireError {
    fn from(e: io::Error) -> Self {
        AcquireError::Io(e)
    }
}

/// Process-lifetime handle on the single-instance lock. Dropping it
/// releases the lock (the fd-lock guard unlocks; closing the file would
/// release it anyway, matching mutex abandonment semantics).
///
/// The inner [`RwLock`] is intentionally leaked: fd-lock guards borrow
/// their lock, and the guard must be `'static` to live inside this
/// self-contained handle. At most one leak happens per acquire.
///
/// On Windows the guard ALSO holds the specified behaviour named mutex handle
/// (`_mutex`) — see the module docs and [`win32`]. `try_acquire_at` /
/// `try_acquire_in` (the test-oriented explicit-path APIs) only take the
/// file lock; the production [`SingleInstanceGuard::try_acquire`] adds
/// the mutex on top.
pub struct SingleInstanceGuard {
    /// File flock. `None` only on Windows when the file lock could
    /// not be taken but the named mutex (the primary exclusion
    /// there) is held — see [`SingleInstanceGuard::try_acquire`].
    _lock: Option<fd_lock::RwLockWriteGuard<'static, std::fs::File>>,
    /// Unix only: flock on the per-kind lock DIRECTORY
    /// (`<kind>.instance.lock.d`). The file flock alone is defeated
    /// by deleting + recreating the lock file while the first
    /// instance lives — its flock sits on an orphaned inode and the
    /// next launch locks the fresh file. A file-level cleaner/sync
    /// does not replace the directory, so this flock keeps
    /// excluding. Windows rests on the named mutex instead (a
    /// directory cannot be opened as a `File` there).
    #[cfg(unix)]
    _dir_lock: Option<fd_lock::RwLockWriteGuard<'static, std::fs::File>>,
    #[cfg(windows)]
    _mutex: Option<windows::Win32::Foundation::HANDLE>,
    path: PathBuf,
}

impl SingleInstanceGuard {
    /// Acquire the single-instance lock for `kind` in the platform config
    /// dir (`settings_store::config_dir`). Equivalent to the specified
    /// `Mutex.WaitOne(0)` check in `Program.Main`.
    ///
    /// On Windows this first takes the specified named mutex
    /// (`{F30BEA7B-...}` / `{41758B52-...}`) so a co-installed copy
    /// and this implementation exclude each other, then the fd-lock file so port
    /// builds that predate the mutex are still detected. A mutex held
    /// by the specified behaviour short-circuits to `AlreadyRunning` without
    /// touching the file lock (the specified behaviour never takes it).
    pub fn try_acquire(kind: InstanceKind) -> Result<Self, AcquireError> {
        #[cfg(windows)]
        {
            // Named mutex — interop with the installed specified AND with
            // current earlier builds. `Err(Io)` degrades to the file lock
            // only (same end state as the pre-mutex build).
            let mutex = match win32::acquire_mutex(kind) {
                Ok(h) => Some(h),
                Err(AcquireError::AlreadyRunning) => return Err(AcquireError::AlreadyRunning),
                Err(AcquireError::Io(e)) => {
                    crate::err_line!("openrecorder: named mutex unavailable ({e}); file lock only");
                    None
                }
            };
            // The named mutex is the primary exclusion on Windows;
            // the file lock only detects pre-mutex builds. A file
            // lock that cannot even be attempted (no config dir, a
            // read-only/squatted lock path) must not defeat the
            // mutex: releasing it and reporting `Io` sends the
            // caller down the forward-first/unguarded path and
            // admits duplicate instances the mutex alone would
            // have excluded. Only `AlreadyRunning` from the file
            // lock (a pre-mutex build really is running) releases
            // the mutex and refuses.
            let Some(dir) = config_dir() else {
                return match mutex {
                    Some(h) => Ok(Self::mutex_only_guard(kind, PathBuf::new(), h)),
                    None => Err(AcquireError::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        "platform config dir unavailable",
                    ))),
                };
            };
            return match Self::try_acquire_in(kind, &dir) {
                Ok(mut guard) => {
                    guard._mutex = mutex;
                    Ok(guard)
                }
                Err(AcquireError::Io(e)) if mutex.is_some() => {
                    crate::err_line!(
                        "openrecorder: instance file lock unavailable ({e}); named mutex only"
                    );
                    Ok(Self::mutex_only_guard(
                        kind,
                        dir.join(kind.lock_file_name()),
                        mutex.expect("checked is_some"),
                    ))
                }
                Err(e) => {
                    // File lock held by a pre-mutex earlier build (or an
                    // I/O failure with no mutex to fall back on) —
                    // release the mutex so we don't squat it while
                    // reporting AlreadyRunning/Io.
                    if let Some(h) = mutex {
                        win32::release_mutex(h);
                    }
                    Err(e)
                }
            };
        }
        #[cfg(not(windows))]
        {
            let dir = config_dir().ok_or_else(|| {
                AcquireError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    "platform config dir unavailable",
                ))
            })?;
            Self::try_acquire_in(kind, &dir)
        }
    }

    /// Windows guard holding only the named mutex — the file lock
    /// could not be attempted, but the mutex alone still excludes
    /// every current build. `path` names where the file lock would
    /// have lived (empty when no config dir resolved).
    #[cfg(windows)]
    fn mutex_only_guard(
        _kind: InstanceKind,
        path: PathBuf,
        mutex: windows::Win32::Foundation::HANDLE,
    ) -> Self {
        SingleInstanceGuard {
            _lock: None,
            _mutex: Some(mutex),
            path,
        }
    }

    /// Acquire the lock with the lock file placed directly at `dir`
    /// (tests pass a temp dir; production passes `config_dir()`).
    pub fn try_acquire_in(kind: InstanceKind, dir: &Path) -> Result<Self, AcquireError> {
        ensure_config_dir(dir)?;
        let dir_lock = Self::acquire_dir_lock(dir, kind.lock_file_name())?;
        Self::acquire_file_lock(&dir.join(kind.lock_file_name()), dir_lock)
    }

    /// Acquire the lock at an explicit file `path`. Split out so tests
    /// can use arbitrary temp files. File flock only — production
    /// goes through [`Self::try_acquire_in`], which adds the Unix
    /// lock-directory flock.
    pub fn try_acquire_at(_kind: InstanceKind, path: &Path) -> Result<Self, AcquireError> {
        Self::acquire_file_lock(path, None)
    }

    /// Headless-playback lock file — same directory as the instance
    /// locks, distinct name so a `--play` run never collides with the
    /// UI instance guard (or the launcher's).
    const PLAYBACK_LOCK_FILE: &str = "playback.instance.lock";

    /// Acquire the headless-playback lock for this config dir.
    ///
    /// `--play` runs BEFORE the single-instance check (scheduled tasks
    /// must work while the UI instance is up), so it cannot reuse the
    /// recorder guard — two overlapping `--play` runs would otherwise
    /// inject input simultaneously with no mutual exclusion (APP-10).
    /// This lock serialises headless playbacks against each other only:
    /// a second `--play` (or `openrecorder-run` once it adopts this
    /// lock) gets `AlreadyRunning` and must refuse to play, while the
    /// UI recorder/launcher keep running unaffected.
    ///
    /// Port-only: C# has no `--play` mode, so there is no specified
    /// mutex to mirror — the lock is the advisory file lock only, on
    /// every platform including Windows (no named mutex, no TCP
    /// server, no broadcast). The file lives in the platform config
    /// dir, so two users' playbacks do not exclude each other; that
    /// matches the instance locks' per-config-dir scope.
    pub fn try_acquire_playback() -> Result<Self, AcquireError> {
        let dir = config_dir().ok_or_else(|| {
            AcquireError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "platform config dir unavailable",
            ))
        })?;
        Self::try_acquire_playback_in(&dir)
    }

    /// Acquire the playback lock with the lock file placed directly at
    /// `dir` (tests pass a temp dir; production passes `config_dir()`).
    pub fn try_acquire_playback_in(dir: &Path) -> Result<Self, AcquireError> {
        ensure_config_dir(dir)?;
        let dir_lock = Self::acquire_dir_lock(dir, Self::PLAYBACK_LOCK_FILE)?;
        Self::acquire_file_lock(&dir.join(Self::PLAYBACK_LOCK_FILE), dir_lock)
    }

    /// Acquire the playback lock at an explicit file `path`. Split out
    /// so tests can use arbitrary temp files.
    pub fn try_acquire_playback_at(path: &Path) -> Result<Self, AcquireError> {
        Self::acquire_file_lock(path, None)
    }

    /// Unix: flock `<dir>/<lock_file_name>.d` (created if missing)
    /// so deleting + recreating the lock file cannot admit a second
    /// instance. Taken BEFORE the file flock: an older build holding
    /// only the file flock still excludes us at the file step (the
    /// dir guard drops with the error), and we exclude older builds
    /// the same way. A marker file inside keeps a plain `rmdir`
    /// from removing the directory under a live holder; recursive
    /// deletion of the whole config dir remains able to defeat any
    /// filesystem lock and is out of scope. Non-Unix: no-op.
    ///
    /// The directory flock is hardening on top of the file flock,
    /// not the exclusion itself: when it cannot be taken for an
    /// I/O reason (a regular file/symlink/FIFO squatting the path,
    /// a permission-stripped directory, a read-only config mount)
    /// the acquire degrades to the file flock alone, which still
    /// excludes every build. Reporting `Io` instead sent callers
    /// down the forward-first/unguarded path — duplicate GUI
    /// instances, or two headless playbacks injecting at once —
    /// over auxiliary state. Only contention (`AlreadyRunning`,
    /// a live holder) refuses.
    fn acquire_dir_lock(
        dir: &Path,
        lock_file_name: &str,
    ) -> Result<Option<fd_lock::RwLockWriteGuard<'static, std::fs::File>>, AcquireError> {
        match Self::try_acquire_dir_lock(dir, lock_file_name) {
            Err(AcquireError::Io(e)) => {
                crate::err_line!(
                    "openrecorder: instance lock directory unavailable ({e}); file lock only"
                );
                Ok(None)
            }
            other => other,
        }
    }

    #[cfg(unix)]
    fn try_acquire_dir_lock(
        dir: &Path,
        lock_file_name: &str,
    ) -> Result<Option<fd_lock::RwLockWriteGuard<'static, std::fs::File>>, AcquireError> {
        let lock_dir = dir.join(format!("{lock_file_name}.d"));
        // A symlink or regular file squatting the path must not
        // redirect the flock somewhere a second launch would not
        // look — report Io; the wrapper degrades to the file
        // flock alone rather than failing the whole acquire.
        if let Ok(meta) = std::fs::symlink_metadata(&lock_dir) {
            if !meta.file_type().is_dir() {
                return Err(AcquireError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "instance lock directory path is not a directory",
                )));
            }
        }
        heal_preexisting_lock_dir_mode(&lock_dir);
        create_lock_dir(&lock_dir)?;
        for _ in 0..10 {
            let file = crate::settings_store::open_directory(&lock_dir)?;
            match flock_exclusive(file) {
                Ok(guard) => {
                    if locked_file_is_current(&guard, &lock_dir) {
                        tighten_lock_entry_mode(&guard, &lock_dir, true);
                        // Marker: makes the directory non-empty so
                        // `rmdir` under a live holder fails. Best-effort
                        // only — the flock above is the exclusion, so a
                        // squatted marker path (stray directory, FIFO,
                        // read-only dir) must not fail or hang the
                        // acquire and send the caller unguarded. Skip
                        // anything already there, and open non-blocking
                        // so a FIFO swapped in after the check cannot
                        // park the launch forever.
                        let marker = lock_dir.join("held");
                        if std::fs::symlink_metadata(&marker).is_err() {
                            use std::os::unix::fs::OpenOptionsExt;
                            let _ = OpenOptions::new()
                                .write(true)
                                .create(true)
                                .truncate(false)
                                .mode(0o600)
                                .custom_flags(libc::O_NONBLOCK)
                                .open(&marker);
                        }
                        return Ok(Some(guard));
                    }
                    drop(guard);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Err(AcquireError::AlreadyRunning);
                }
                Err(e) => return Err(AcquireError::Io(e)),
            }
        }
        Err(AcquireError::Io(io::Error::other(
            "instance lock directory kept being replaced",
        )))
    }

    #[cfg(not(unix))]
    fn try_acquire_dir_lock(
        _dir: &Path,
        _lock_file_name: &str,
    ) -> Result<Option<fd_lock::RwLockWriteGuard<'static, std::fs::File>>, AcquireError> {
        Ok(None)
    }

    /// The file-lock core shared by [`Self::try_acquire_at`] and the
    /// playback lock: open (creating) the file and take a non-blocking
    /// exclusive flock. `AlreadyRunning` on contention, `Io` on any
    /// other failure.
    ///
    /// Two stale-lock guards:
    /// - A non-regular lock target (FIFO/device via a stray symlink)
    ///   is rejected: flock on such nodes is either an error or, for
    ///   e.g. `/dev/null`, succeeds per-open — either way it cannot
    ///   exclude a second instance, and silently running unguarded
    ///   is worse than the caller's `Io` degraded path.
    /// - On Unix the locked fd must still be the file `path` names
    ///   after the flock lands. If the lock file was unlinked and
    ///   recreated between open and flock (config cleaner, sync
    ///   tool), the flock sits on an orphaned inode while the next
    ///   launch locks the new file — two live instances. Detect the
    ///   swap and retry on the current file instead.
    fn acquire_file_lock(
        path: &Path,
        dir_lock: Option<fd_lock::RwLockWriteGuard<'static, std::fs::File>>,
    ) -> Result<Self, AcquireError> {
        // Windows exclusion rests on the named mutex; the
        // directory lock is only held on Unix.
        #[cfg(windows)]
        let _ = dir_lock;
        // Bounded: a path being replaced in a tight loop is a broken
        // config dir, not a race to chase forever.
        for _ in 0..10 {
            let file = open_lock_file(path)?;
            if !file.metadata()?.is_file() {
                return Err(AcquireError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "instance lock path is not a regular file",
                )));
            }
            match flock_exclusive(file) {
                Ok(guard) => {
                    if locked_file_is_current(&guard, path) {
                        tighten_lock_entry_mode(&guard, path, false);
                        return Ok(SingleInstanceGuard {
                            _lock: Some(guard),
                            #[cfg(unix)]
                            _dir_lock: dir_lock,
                            #[cfg(windows)]
                            _mutex: None,
                            path: path.to_path_buf(),
                        });
                    }
                    // The file we locked is no longer the file at
                    // `path` — drop the orphan flock and retry on
                    // whatever replaced it.
                    drop(guard);
                }
                Err(e) => {
                    if e.kind() == io::ErrorKind::WouldBlock {
                        return Err(AcquireError::AlreadyRunning);
                    }
                    return Err(AcquireError::Io(e));
                }
            }
        }
        Err(AcquireError::Io(io::Error::other(
            "instance lock file kept being replaced",
        )))
    }

    /// Path of the lock file this guard holds.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Heal a pre-existing lock directory stripped of owner read
/// or execute — minted `0000` under an extreme umask before
/// [`create_lock_dir`]'s fresh-creation heal existed, or
/// chmod-ed since. Without owner read the directory cannot be
/// opened for the flock, and without execute the `held`
/// marker inside it cannot be reached, so every launch
/// degraded to the file flock alone until the directory was
/// removed by hand; nothing ever repaired the mode.
///
/// Only a real directory (never a symlink — its target is not
/// ours to chmod) owned by the effective user is healed, and
/// only when owner read/execute is actually missing: a
/// healthy `0700` (or read-only `0500`, whose flock still
/// works from a read-only fd) keeps its owner bits exactly,
/// and another user's directory is left alone. The healed
/// mode is exactly `0700`, the mode creation requests, so
/// group/other and special bits are cleared rather than
/// widened. Best-effort like the tightening: the chmod goes
/// through an opened fd re-checked against the named entry,
/// or — when the stripped mode has no owner read bit to open
/// with — through the named entry re-checked immediately
/// before, so a swapped-in symlink's target is never
/// chmod-ed (a swapper would need write access to the
/// containing config directory, where they could already
/// replace the lock directory outright). Failure (read-only
/// mount) is ignored; the caller degrades to the file flock
/// as before.
#[cfg(unix)]
fn heal_preexisting_lock_dir_mode(lock_dir: &Path) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(named) = std::fs::symlink_metadata(lock_dir) else {
        return;
    };
    if !named.file_type().is_dir() {
        return;
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if named.uid() != euid {
        return;
    }
    let broken = |mode: u32| mode & 0o500 != 0o500;
    if !broken(named.permissions().mode() & 0o777) {
        return;
    }
    match crate::settings_store::open_directory(lock_dir) {
        Ok(opened) => {
            let Ok(current) = opened.metadata() else {
                return;
            };
            if current.dev() != named.dev() || current.ino() != named.ino() || current.uid() != euid
            {
                return;
            }
            if broken(current.permissions().mode() & 0o777) {
                let _ = opened.set_permissions(std::fs::Permissions::from_mode(0o700));
            }
        }
        Err(_) => {
            if let Ok(rechecked) = std::fs::symlink_metadata(lock_dir) {
                if rechecked.file_type().is_dir()
                    && rechecked.uid() == euid
                    && rechecked.dev() == named.dev()
                    && rechecked.ino() == named.ino()
                    && broken(rechecked.permissions().mode() & 0o777)
                {
                    let _ =
                        std::fs::set_permissions(lock_dir, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
}

/// Create the lock directory (and any missing ancestors, as
/// the old recursive create did) owner-only: `flock(LOCK_EX)`
/// works on a read-only fd, so a world-readable lock directory
/// in a traversable config dir would let any other local user
/// hold this flock and block every launch.
///
/// `mkdir`'s mode is masked by the process umask, so under an
/// extreme umask (`0777`, or `0277` stripping owner write) a
/// directory created here lands `0000`/`0500` despite the
/// requested `0700` — opening/flocking it, or creating the
/// `held` marker inside it, then fails and every launch
/// silently degrades to the file flock alone. Heal a
/// directory this call creates back to usable owner access
/// before descending (the leaf exactly `0700`, a created
/// shared ancestor only regaining owner `rwx`), reusing the
/// settings store's helper with its symlink/identity guards.
/// An existing directory — including one a concurrent creator
/// won the race for — is left exactly as found here (the
/// caller separately heals a pre-existing lock directory
/// stripped of owner read/execute; see
/// [`heal_preexisting_lock_dir_mode`]); the caller's
/// best-effort tightening still strips group/other from it
/// once the flock lands.
#[cfg(unix)]
fn create_lock_dir(lock_dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut missing: Vec<&Path> = Vec::new();
    let mut cursor = Some(lock_dir);
    while let Some(path) = cursor {
        if path.as_os_str().is_empty() || std::fs::symlink_metadata(path).is_ok() {
            break;
        }
        missing.push(path);
        cursor = path.parent();
    }
    // `missing` is leaf-first; create root-first, leaf last,
    // healing each created level before descending into it.
    for (index, path) in missing.iter().rev().enumerate() {
        let is_leaf = index + 1 == missing.len();
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(path) {
            Ok(()) => {
                crate::settings_store::heal_freshly_created_dir_mode(path, is_leaf);
            }
            // Another creator got there first (or an ancestor
            // is a symlink to a directory): fine as long as a
            // directory is there now, and it is not ours to
            // chmod.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Heal a pre-existing lock file stripped of owner read —
/// minted `0000` under an extreme umask before
/// [`open_lock_file`]'s fresh-creation heal existed, or
/// chmod-ed since. Neither the read/write open nor the
/// read-only fallback can open such a file for a non-root
/// owner, so every launch reported `Io` and ran unguarded
/// (duplicate GUI instances, overlapping headless playbacks)
/// until the file was removed by hand; nothing ever repaired
/// the mode. This is the lock directory's healed failure one
/// entry over (see [`heal_preexisting_lock_dir_mode`]).
///
/// Only a real regular file (never a symlink — its target is
/// not ours to chmod) owned by the effective user is healed,
/// and only when owner read is actually missing: a healthy
/// `0600` and a read-only `0400` (whose flock still works
/// from a read-only fd) keep their owner bits exactly, and
/// another user's file is left alone. Exactly the owner-read
/// bit is restored, preserving every other bit as found; the
/// caller's tightening still strips group/other once the
/// flock lands. Best-effort like the tightening: the chmod
/// goes through an opened fd re-checked against the named
/// entry when the mode lets one in (owner write), or —
/// when no owner bit admits an open — through the named
/// entry re-checked immediately before, so a swapped-in
/// symlink's target is never chmod-ed (a swapper would need
/// write access to the containing config directory, where
/// they could already replace the lock file outright).
/// Failure (read-only mount) is ignored; the caller reports
/// `Io` as before.
#[cfg(unix)]
fn heal_preexisting_lock_file_mode(path: &Path) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let Ok(named) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !named.file_type().is_file() {
        return;
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if named.uid() != euid {
        return;
    }
    let broken = |mode: u32| mode & 0o400 == 0;
    if !broken(named.permissions().mode() & 0o7777) {
        return;
    }
    // A write-only file can still be opened write-only, and
    // the fd chmod is immune to a path swap. `O_NONBLOCK` so
    // a FIFO swapped in after the check cannot park the open
    // (it fails the identity re-check below in any case).
    if let Ok(opened) = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        if let Ok(current) = opened.metadata() {
            if current.is_file()
                && current.dev() == named.dev()
                && current.ino() == named.ino()
                && current.uid() == euid
            {
                let mode = current.permissions().mode() & 0o7777;
                if broken(mode) {
                    let _ = opened.set_permissions(std::fs::Permissions::from_mode(mode | 0o400));
                }
                return;
            }
        }
        return;
    }
    if let Ok(rechecked) = std::fs::symlink_metadata(path) {
        let mode = rechecked.permissions().mode() & 0o7777;
        if rechecked.file_type().is_file()
            && rechecked.uid() == euid
            && rechecked.dev() == named.dev()
            && rechecked.ino() == named.ino()
            && broken(mode)
        {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o400));
        }
    }
}

/// Open (creating) the lock file. On Unix, fall back to a read-only
/// open when the read/write open fails: `flock(LOCK_EX)` works on a
/// read-only fd, and a lock file left read-only (restored backup, an
/// earlier privileged launch, a read-only config mount) must still
/// exclude — reporting `Io` instead sends every launch down the
/// caller's forward-first/unguarded path. The caller's regular-file
/// and current-inode checks still apply to the fallback fd, and a
/// missing file in an unwritable dir still surfaces the original
/// error. Windows keeps the read/write open only: its file lock is
/// a legacy-build detector behind the named mutex.
///
/// The requested `0600` creation mode is masked by the process
/// umask, so under an extreme umask (`0777`, or `0277` stripping
/// owner write) a fresh lock file landed `0000`/`0400` despite
/// the request — the creating fd still flocked, but a `0000`
/// file could never be opened again (both opens above fail for
/// a non-root owner), so every later launch reported `Io` and
/// ran unguarded until the file was removed by hand, exactly
/// the lock directory's healed failure one entry over. Creation
/// is therefore exclusive first: only a file this call created
/// is healed back to exactly `0600` (group/other were never
/// granted, so nothing is widened), through its own fd. An
/// existing file — read-only, wide-open, another user's, a
/// symlink's target — takes the plain opens below untouched,
/// as before, except a real file of ours stripped of owner
/// read, which first regains that bit (see
/// [`heal_preexisting_lock_file_mode`]); the caller's
/// tightening still strips group/other from a wide-open real
/// entry once the flock lands. A
/// dangling symlink's target is created exclusively at its
/// resolved path so it heals the same way; a longer dangling
/// chain keeps the old create-through-the-link behaviour.
///
/// Every unix open here is non-blocking: a FIFO squatting the
/// lock path (or swapped in behind a symlink) whose mode lets
/// the read-only fallback in but not the read/write open —
/// `0400` for a non-root owner — parked that fallback in
/// `open` forever, before the caller's non-regular rejection
/// could run, and the launch hung instead of degrading.
/// `O_NONBLOCK` is inert on the regular files (and
/// directories) the caller accepts/rejects by fd metadata.
fn open_lock_file(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // A pre-existing file stripped of owner read can be
        // opened by neither open below; heal it first (see
        // `heal_preexisting_lock_file_mode`). A missing or
        // healthy entry is untouched.
        heal_preexisting_lock_file_mode(path);
        // Heal a file this call just created (see above).
        // Best-effort: the flock works through this fd either
        // way, and a chmod failure must not turn an acquired
        // lock into an error.
        let heal_fresh = |file: &std::fs::File| {
            if let Ok(md) = file.metadata() {
                if md.permissions().mode() & 0o777 != 0o600 {
                    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
                }
            }
        };
        let create_fresh = |target: &Path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NONBLOCK)
                .open(target)
        };
        // Bounded retries for the entry vanishing between the
        // exclusive create and the existing-file open (a config
        // cleaner racing the launch): each pass either creates
        // the file, opens the existing one, or errors.
        let mut last_err = None;
        for _ in 0..4 {
            match create_fresh(path) {
                Ok(file) => {
                    heal_fresh(&file);
                    return Ok(file);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    // Not creatable and not plainly existing
                    // (missing parent, unwritable dir, symlink
                    // loop): keep the old read-only fallback
                    // for whatever is there, else surface the
                    // creation error as the old open did.
                    if let Ok(file) = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(path) {
                        return Ok(file);
                    }
                    return Err(e);
                }
            }
            // Something is already at the path. A dangling
            // symlink's target is created exclusively (and
            // healed) at its resolved path; anything else —
            // a real file, a symlink to one, a directory, a
            // FIFO — takes the plain opens, mode untouched.
            // The plain open creates only for a dangling chain
            // the exclusive target create could not land: an
            // entry that merely vanished since the check above
            // must go round the loop and be created exclusively
            // (and healed), not minted unhealed here.
            let mut create_through = false;
            if let Ok(md) = std::fs::symlink_metadata(path) {
                if md.file_type().is_symlink() && std::fs::metadata(path).is_err() {
                    if let Ok(link) = std::fs::read_link(path) {
                        let target = if link.is_absolute() {
                            link
                        } else {
                            path.parent()
                                .map(|parent| parent.join(&link))
                                .unwrap_or(link)
                        };
                        match create_fresh(&target) {
                            Ok(file) => {
                                heal_fresh(&file);
                                return Ok(file);
                            }
                            // The target appeared meanwhile, or
                            // is itself a dangling link: fall
                            // through to the plain opens, which
                            // follow the chain as before.
                            Err(_) => create_through = true,
                        }
                    }
                }
            }
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create(create_through)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            {
                Ok(file) => return Ok(file),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // Vanished between the checks above (or a
                    // dangling chain whose final target's
                    // parent is missing): retry the exclusive
                    // create, which surfaces the real error if
                    // it still cannot land.
                    last_err = Some(e);
                }
                Err(e) => {
                    if let Ok(file) = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(path) {
                        return Ok(file);
                    }
                    return Err(e);
                }
            }
        }
        return Err(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "lock file kept vanishing")
        }));
    }
    #[cfg(not(unix))]
    {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        opts.open(path)
    }
}

/// Non-blocking exclusive flock on `file`, returned as a `'static`
/// guard. The inner [`RwLock`] is leaked so the guard can live
/// inside [`SingleInstanceGuard`]; on failure the leak is reclaimed
/// (leaving it would pin one fd per failed probe).
fn flock_exclusive(
    file: std::fs::File,
) -> io::Result<fd_lock::RwLockWriteGuard<'static, std::fs::File>> {
    let lock: &'static mut RwLock<std::fs::File> = Box::leak(Box::new(RwLock::new(file)));
    // Raw pointer for the failure path: `try_write` mutably borrows
    // `*lock` for the whole match (the Ok guard is 'static), so the
    // reclaim cannot reborrow `lock` — a raw pointer carries no
    // borrow.
    let raw = lock as *mut RwLock<std::fs::File>;
    match lock.try_write() {
        Ok(guard) => Ok(guard),
        Err(e) => {
            // SAFETY: `raw` came from `Box::leak` above, no guard
            // exists, and no other reference to the allocation is
            // used afterwards. Dropping the Box releases the RwLock
            // and closes the fd.
            unsafe {
                drop(Box::from_raw(raw));
            }
            Err(e)
        }
    }
}

/// True when `path` still names the same file as the locked `file`
/// (Unix dev+inode identity; `fs::metadata` follows symlinks, matching
/// the open that produced `file`). A missing/replaced path is `false`.
/// Non-Unix platforms skip the check: Windows exclusion rests on the
/// named mutex, the file lock there is only a legacy-build detector.
fn locked_file_is_current(file: &std::fs::File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), std::fs::metadata(path)) {
            (Ok(locked), Ok(named)) => locked.dev() == named.dev() && locked.ino() == named.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

/// Best-effort: strip group/other access from a lock entry an
/// older build created wide-open (creation is already owner-only;
/// see `open_lock_file` and the lock-directory creation). The
/// owner's bits are kept, so a read-only lock file stays
/// read-only. Only the entry itself is chmod-ed, through the
/// locked fd: a symlink squatting the lock path is followed for
/// the flock, but its target's mode must not change, and the
/// fd's identity must still match the named entry. Failure
/// (another user's entry, a read-only mount) is ignored — the
/// flock above is the exclusion, and tightening must never turn
/// an acquired lock into an error.
fn tighten_lock_entry_mode(file: &std::fs::File, path: &Path, want_dir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Ok(named) = std::fs::symlink_metadata(path) else {
            return;
        };
        let entry_ok = if want_dir {
            named.file_type().is_dir()
        } else {
            named.file_type().is_file()
        };
        if !entry_ok {
            return;
        }
        let Ok(locked) = file.metadata() else {
            return;
        };
        if locked.dev() != named.dev() || locked.ino() != named.ino() {
            return;
        }
        let mode = locked.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(mode & 0o700));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path, want_dir);
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if let Some(h) = self._mutex.take() {
            win32::release_mutex(h);
        }
    }
}

// ---------------------------------------------------------------------------
// Second-instance forwarding (C# LastOpenFile + WM_SHOWME equivalent)
// ---------------------------------------------------------------------------

/// What a second instance asks the running one to do. Mirrors the specified
/// `LastOpenFile` value plus the switches that influence playback; C#
/// only forwards the path, the extra flags are a documented superset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShowMeRequest {
    /// `.mcr` path to open, or `None`/empty for a plain "bring to front".
    pub path: Option<PathBuf>,
    /// `/a` or AutoPlayShellOpen — start playback immediately.
    pub autoplay: bool,
    /// `/c` or AutoCloseShellOpen — close after playback finishes.
    pub autoclose: bool,
    /// `/sched` — open the scheduler dialog.
    pub scheduler: bool,
}

/// Rebuild a path from its `as_encoded_bytes` form (the wire
/// carries exactly those bytes, so a non-UTF-8 Unix name survives
/// the forward byte-for-byte).
fn path_buf_from_encoded_bytes(bytes: &[u8]) -> PathBuf {
    // SAFETY: the bytes came from `OsStr::as_encoded_bytes` on the
    // sending side (same machine, same encoding), so they are
    // validly encoded by construction.
    PathBuf::from(unsafe { std::ffi::OsString::from_encoded_bytes_unchecked(bytes.to_vec()) })
}

impl ShowMeRequest {
    /// Wire encoding. Two layouts share the socket:
    ///
    /// - **legacy** (default): `path\nflags\n` — path verbatim on the
    ///   first line, comma-separated flag tokens on the second. This is
    ///   what every pre-v2 peer speaks, so it is kept whenever the path
    ///   cannot corrupt it.
    /// - **v2** (when `path` contains `'\n'`/`'\r'` or is not valid
    ///   UTF-8, which the legacy layout cannot represent verbatim):
    ///   `"openrecorder-instance-v2\n" flags "\n" path_len "\n" path_bytes` where `path_len`
    ///   is the decimal UTF-8 byte length of `path` and `path_bytes` is
    ///   the exact tail of the message. The path is last so it needs no
    ///   terminator and may itself contain newlines.
    ///
    /// Version tolerance: [`ShowMeRequest::decode`] accepts BOTH layouts,
    /// so request *parsing* is backward compatible — a new server still
    /// understands what an old second instance sends. The greeting
    /// handshake is NOT fully tolerant, though: a pre-greeting client
    /// writes its request and closes without ever reading the greeting,
    /// leaving unread inbound data on its socket — its kernel then sends
    /// RST on close, which can reset the server's read before the request
    /// bytes are consumed and the request is silently dropped. Serving
    /// such clients is therefore best-effort in the mixed-version window
    /// only. The reverse direction stays unreachable regardless of wire
    /// layout: `send_request` requires the greeting first and
    /// pre-greeting servers never send one.
    fn encode(&self) -> Vec<u8> {
        let path: &Path = self.path.as_deref().unwrap_or(Path::new(""));
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let mut flags = Vec::new();
        if self.autoplay {
            flags.push("autoplay");
        }
        if self.autoclose {
            flags.push("autoclose");
        }
        if self.scheduler {
            flags.push("scheduler");
        }
        let flags = flags.join(",");
        // v2 whenever the legacy line layout cannot carry the path
        // verbatim: embedded newline/CR, non-UTF-8 bytes (legal
        // on Unix) that a lossy decode would mangle with U+FFFD
        // into a different file name, or a path that IS the v2
        // magic — its legacy first line would be read back as a
        // v2 frame header and the request dropped as malformed.
        if path_bytes.contains(&b'\n')
            || path_bytes.contains(&b'\r')
            || path.to_str().is_none()
            || path_bytes == b"openrecorder-instance-v2"
        {
            let mut out = Vec::with_capacity(3 + flags.len() + 1 + 20 + 1 + path_bytes.len());
            out.extend_from_slice(b"openrecorder-instance-v2\n");
            out.extend_from_slice(flags.as_bytes());
            out.push(b'\n');
            out.extend_from_slice(path_bytes.len().to_string().as_bytes());
            out.push(b'\n');
            out.extend_from_slice(path_bytes);
            out
        } else {
            let mut out = Vec::with_capacity(path_bytes.len() + 1 + flags.len() + 1);
            out.extend_from_slice(path_bytes);
            out.push(b'\n');
            out.extend_from_slice(flags.as_bytes());
            out.push(b'\n');
            out
        }
    }

    /// Decode either wire layout. Operates on raw bytes: the v2
    /// `path_len` counts bytes, so a `from_utf8_lossy` pass BEFORE
    /// parsing could shift offsets when the payload holds invalid
    /// UTF-8. The extracted path bytes are kept verbatim.
    fn decode(buf: &[u8]) -> Self {
        if buf.starts_with(b"openrecorder-instance-v2\n") {
            // A v2-marked buffer that fails strict decode is treated as
            // a plain "bring to front" — NOT legacy-parsed, or the magic
            // header line would surface as a bogus `.mcr` path.
            return Self::decode_v2(buf).unwrap_or_default();
        }
        // Byte-wise, like v2: a legacy peer's path line is taken
        // verbatim (an old build only ever sent UTF-8, but nothing
        // here needs to lossy-decode it either).
        let mut lines = buf.split(|b| *b == b'\n');
        let path = lines.next().unwrap_or(b"");
        // `str::lines` stripped a trailing `\r` (CRLF peers).
        let path = path.strip_suffix(b"\r").unwrap_or(path);
        let flags = lines.next().unwrap_or(b"");
        let flags = flags.strip_suffix(b"\r").unwrap_or(flags);
        ShowMeRequest {
            path: if path.is_empty() {
                None
            } else {
                Some(path_buf_from_encoded_bytes(path))
            },
            autoplay: flags.split(|b| *b == b',').any(|f| f == b"autoplay"),
            autoclose: flags.split(|b| *b == b',').any(|f| f == b"autoclose"),
            scheduler: flags.split(|b| *b == b',').any(|f| f == b"scheduler"),
        }
    }

    /// `"openrecorder-instance-v2\n" flags "\n" path_len "\n" path_bytes` — `None` on any
    /// malformed field so the caller can fall back to `Default`.
    fn decode_v2(buf: &[u8]) -> Option<ShowMeRequest> {
        let rest = buf.strip_prefix(b"openrecorder-instance-v2\n")?;
        // flags line
        let nl1 = rest.iter().position(|b| *b == b'\n')?;
        let flags = &rest[..nl1];
        let after_flags = &rest[nl1 + 1..];
        // path_len line
        let nl2 = after_flags.iter().position(|b| *b == b'\n')?;
        let len_str = std::str::from_utf8(&after_flags[..nl2]).ok()?;
        let path_len: usize = len_str.parse().ok()?;
        let path_bytes = &after_flags[nl2 + 1..];
        // Strict: the declared length must consume the whole tail —
        // the encoder never emits trailing bytes.
        if path_len != path_bytes.len() {
            return None;
        }
        let path_bytes = &path_bytes[..path_len];
        Some(ShowMeRequest {
            path: if path_bytes.is_empty() {
                None
            } else {
                Some(path_buf_from_encoded_bytes(path_bytes))
            },
            autoplay: flags.split(|b| *b == b',').any(|f| f == b"autoplay"),
            autoclose: flags.split(|b| *b == b',').any(|f| f == b"autoclose"),
            scheduler: flags.split(|b| *b == b',').any(|f| f == b"scheduler"),
        })
    }
}

/// Hard cap on a forwarded request so a misbehaving client cannot make
/// the server allocate unboundedly. Real requests are a few hundred bytes.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// Hard cap on concurrently served instance-server connections. Each
/// connection gets its own handler thread that can park for up to
/// `TOTAL_IO_TIMEOUT` on a silent or slow-dribbling peer, so without a
/// cap any local process could flood the loopback port and force
/// unbounded thread/memory growth. Real second instances are a
/// handful at most; connections past the cap are closed on accept,
/// before the greeting, and a legitimate launch can simply retry
/// once a slot frees (handlers always self-terminate at the I/O
/// deadlines).
const MAX_CONCURRENT_CLIENTS: usize = 16;

/// Connect timeout for the second-instance client. The server is on
/// loopback so this only guards against a hung accept backlog.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
/// Per-read timeout so a stalled client cannot park the accept loop.
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Whole-transfer deadline — bounds head-of-line blocking even when a
/// client trickles bytes just under the per-read timeout.
const TOTAL_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Greeting the server writes on accept BEFORE reading the request.
/// The client verifies it before sending anything, so a port collision
/// with a foreign service can never receive `ShowMeRequest` bytes —
/// the deterministic `port_for_mutex` mapping makes collisions possible
/// in principle.
const INSTANCE_GREETING: &[u8] = b"openrecorder-instance-greeting\n";

/// OS-user scope mixed into the loopback port so one user's instance
/// server never answers another user's second instance (AC24
/// cross-session leak: the fd-lock is per-config-dir, i.e. per-user,
/// but the old mutex-name-only build was machine-global, so user B's
/// launch forwarded B's file path into user A's recorder).
///
/// Unix uses the real uid (`libc::getuid`, not the spoofable `USER`
/// env var); Windows uses the logon `USERNAME`. When the identity
/// cannot be determined the scope is empty and this implementation falls back to
/// the legacy machine-global mapping — reachable on Windows only when
/// `USERNAME` is unset, which a logon session essentially never does.
fn user_scope() -> String {
    #[cfg(unix)]
    {
        // SAFETY: getuid is async-signal-safe and has no failure mode.
        format!("uid:{}", unsafe { libc::getuid() })
    }
    #[cfg(windows)]
    {
        match std::env::var("USERNAME") {
            Ok(name) if !name.is_empty() => format!("user:{name}"),
            _ => String::new(),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        String::new()
    }
}

/// Scope mixed into the loopback port: the platform config dir when
/// known, else the OS-user scope. The config dir is per-user AND
/// per-config-context (`HOME`/`XDG_CONFIG_HOME` variants get different
/// dirs), which closes both halves of AL9 — the fd-lock lives in the
/// same dir, so a second instance's guard and its port always agree
/// about which first instance it belongs to. Falls back to
/// [`user_scope`] when no config dir resolves.
fn port_scope() -> String {
    match config_dir() {
        Some(dir) => port_scope_for(&dir),
        None => user_scope(),
    }
}

/// Scope for one config dir, canonicalised so alternate spellings of
/// the same dir (symlinked `HOME`, a `/.` component in
/// `XDG_CONFIG_HOME`) agree. Guard identity is the lock file's
/// inode, so those spellings contend on the same flock; hashing the
/// raw spelling instead sent the second instance to a port nobody
/// listens on and the opened file was silently lost. Falls back to
/// the raw spelling when the dir cannot be canonicalised (not yet
/// created, no permission) — both launches then hash the same raw
/// spelling they resolved.
fn port_scope_for(dir: &Path) -> String {
    let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    scope_for_path(&resolved)
}

/// Lossless scope string for one config-dir path. UTF-8 paths keep
/// the historical `cfg:<path>` spelling (and thus the historical
/// port); a non-UTF-8 path is hex-encoded instead of going through
/// lossy `display()`, whose replacement chars made two dirs
/// differing only in invalid bytes hash to the same port — one
/// context's forwards then landed in the other's server.
fn scope_for_path(path: &Path) -> String {
    match path.to_str() {
        Some(s) => format!("cfg:{s}"),
        None => {
            let mut out = String::from("cfg-bytes:");
            for b in path.as_os_str().as_encoded_bytes() {
                out.push_str(&format!("{b:02x}"));
            }
            out
        }
    }
}

/// Pre-canonicalisation scope, when it differs: builds before the
/// canonicalised scope listen on the raw-spelling port, so the
/// forward path tries it during the upgrade window (same role as
/// [`legacy_instance_addr`]).
fn raw_port_scope() -> Option<String> {
    let dir = config_dir()?;
    let raw = scope_for_path(&dir);
    (raw != port_scope_for(&dir)).then_some(raw)
}

/// Deterministic loopback port for `kind`, derived from the specified behaviour
/// mutex name. Collisions are possible in principle; on bind failure the
/// server reports the error and forwarding degrades to "second instance
/// exits without notifying" (same end state as C# when no window exists).
///
/// Kept byte-identical to the pre-fix mapping: it is the LEGACY port
/// old builds listen on, and the forward path still tries it as a
/// fallback while an old build is running (upgrade window) — see
/// [`forward_to_instance`]. New builds bind the per-user port from
/// [`port_for_mutex_scoped`] instead.
fn port_for_mutex(mutex_name: &str) -> u16 {
    const BASE: u32 = 49152; // IANA dynamic/private range start
    const RANGE: u32 = 16384;
    // FNV-1a — `DefaultHasher` output is not stable across Rust
    // toolchains, which would strand a still-running old instance on a
    // different port after an upgrade.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in mutex_name.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (BASE + (h % RANGE as u64) as u32) as u32 as u16
}

/// Deterministic loopback port for `kind` + `scope`: the FNV-1a hash
/// covers the mutex name, a NUL separator, then the scope string, so
/// two OS users never share a port for the same kind. An empty scope
/// reproduces the legacy [`port_for_mutex`] mapping.
fn port_for_mutex_scoped(mutex_name: &str, scope: &str) -> u16 {
    if scope.is_empty() {
        return port_for_mutex(mutex_name);
    }
    const BASE: u32 = 49152; // IANA dynamic/private range start
    const RANGE: u32 = 16384;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in mutex_name
        .as_bytes()
        .iter()
        .chain(b"\0")
        .chain(scope.as_bytes())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (BASE + (h % RANGE as u64) as u32) as u32 as u16
}

/// Loopback address the first instance listens on and second instances
/// connect to. Per-config-dir: this implementation mixes in [`port_scope`], so a
/// second user's launch never reaches this user's server (their
/// fd-lock is per-config-dir, so their guard succeeds and they become
/// their own first instance instead), and neither does a second
/// config context of the same user (AL9).
pub fn instance_addr(kind: InstanceKind) -> SocketAddr {
    SocketAddr::from((
        [127, 0, 0, 1],
        port_for_mutex_scoped(kind.mutex_name(), &port_scope()),
    ))
}

/// Pre-fix loopback address: the mutex-name-only build old builds
/// listen on. Used ONLY as a forward fallback while an old build is
/// still running (upgrade window); new builds never bind it.
fn legacy_instance_addr(kind: InstanceKind) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port_for_mutex(kind.mutex_name())))
}

/// Second-instance side: send `request` to the already-running instance
/// at `addr`. Returns `Ok(())` once the bytes are written; the caller
/// should then exit 0 regardless of later playback outcome — same as the
/// `return 0` after `PostMessage`.
///
/// Requests larger than [`MAX_REQUEST_BYTES`] are rejected HERE, before
/// connecting: the server drops them on size alone, so sending them
/// would be accepted-then-silently-dropped with a misleading `Ok(())`
/// (AC24 residual, fixed 2026-12-11 — a >64 KiB path cannot be a real
/// `.mcr` argument anyway). The caller sees `InvalidData` and can
/// report it instead of exiting as if the forward succeeded.
pub fn send_request(addr: SocketAddr, request: &ShowMeRequest) -> io::Result<()> {
    send_request_with_greeting_timeout(addr, request, TOTAL_IO_TIMEOUT)
}

/// [`send_request`] with a caller-chosen greeting budget.
/// `forward_to_instance` passes a short one: a real instance server
/// greets on accept (its handler thread never waits on the UI), so
/// a peer silent for longer is a foreign service squatting the
/// deterministic port — waiting out the full total deadline on
/// each candidate address would stall the second launch (and, on
/// Windows, the broadcast fallback) for ~10s per address and let a
/// silent fallback port eat the whole startup-retry window before
/// the scoped port is tried again.
fn send_request_with_greeting_timeout(
    addr: SocketAddr,
    request: &ShowMeRequest,
    greeting_timeout: Duration,
) -> io::Result<()> {
    let encoded = request.encode();
    if encoded.len() as u64 > MAX_REQUEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request exceeds 64 KiB",
        ));
    }
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    // Handshake first: only a real instance server sends the greeting.
    // A foreign service on the collided port gets an empty connection
    // and no `ShowMeRequest` bytes. `read_exact` alone would loop per
    // read under the per-read IO_TIMEOUT, so a dribbling peer could
    // stretch the 31-byte greeting to ~2xIO_TIMEOUT — enforce the same
    // total deadline the server's request read uses.
    let deadline = Instant::now() + greeting_timeout;
    let mut greeting = vec![0u8; INSTANCE_GREETING.len()];
    let mut filled = 0;
    while filled < greeting.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "greeting transfer deadline exceeded",
            ));
        }
        stream.set_read_timeout(Some(remaining.min(IO_TIMEOUT)))?;
        match stream.read(&mut greeting[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed before greeting",
                ));
            }
            Ok(n) => filled += n,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    if greeting != INSTANCE_GREETING {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "instance endpoint did not greet",
        ));
    }
    stream.write_all(&encoded)?;
    // The request bytes are handed off; the server dispatches on
    // the EOF that the drop below delivers either way. A shutdown
    // error here must not turn this into a failed attempt —
    // `forward_to_instance` would try the next address (or the
    // Windows broadcast) and the file would open twice.
    let _ = stream.shutdown(std::net::Shutdown::Both);
    Ok(())
}

/// Convenience wrapper: forward `request` to the running instance of
/// `kind` (the specified `LastOpenFile` + `WM_SHOWME` broadcast equivalent).
///
/// On Windows the TCP socket is tried FIRST: a earlier build answers it,
/// the installed specified does not (its `Program.Main` second-instance
/// path is `LastOpenFile` + `PostMessage(HWND_BROADCAST, WM_SHOWME)`),
/// so a failed socket send falls back to that exact Win32 protocol —
/// see [`win32::broadcast_showme`]. The fallback also covers a port
/// first-instance whose TCP server failed to bind but whose broadcast
/// listener is alive.
///
/// Both TCP attempts are per-config-dir ports ([`instance_addr`]); the
/// legacy mutex-name-only build is tried second so a second instance
/// launched during an upgrade still reaches an old build that is
/// still running and only listens there. The legacy try is safe: it
/// only fires when the scoped port has no listener, i.e. no new-build
/// first instance of THIS user exists — a second user never reaches
/// this path at all (their fd-lock is per-config-dir, so their guard
/// succeeds and they become their own first instance).
///
/// Startup race: the first instance takes the instance lock BEFORE
/// binding its [`InstanceServer`] (file-association registration and
/// other startup work sit between the two), so a second launch in
/// that window already sees `AlreadyRunning` while nothing listens
/// yet. `ConnectionRefused` therefore retries for up to
/// [`FORWARD_RETRY_DEADLINE`] instead of failing at once — the caller
/// exits 0 either way, so a refused forward would silently lose the
/// `.mcr` the user just opened. Only refusal retries: a greeting
/// mismatch (foreign service on the port) or an oversized request
/// cannot heal by waiting. On Windows the broadcast fallback runs
/// only after the retry window, so a still-starting first instance
/// gets the request over TCP rather than a broadcast posted before
/// its listener window exists (which it would then clear from
/// `LastOpenFile` at startup, losing the file); the cost is that a
/// second launch against a co-installed copy with no TCP server
/// waits out the deadline before broadcasting.
pub fn forward_to_instance(kind: InstanceKind, request: &ShowMeRequest) -> io::Result<()> {
    let deadline = Instant::now() + FORWARD_RETRY_DEADLINE;
    // Canonical scoped port first, then the raw-spelling scoped port
    // a pre-canonicalisation build may still listen on, then legacy.
    let mut addrs = vec![instance_addr(kind)];
    if let Some(raw) = raw_port_scope() {
        addrs.push(SocketAddr::from((
            [127, 0, 0, 1],
            port_for_mutex_scoped(kind.mutex_name(), &raw),
        )));
    }
    addrs.push(legacy_instance_addr(kind));
    loop {
        let mut scoped = None;
        let mut refused = false;
        for addr in &addrs {
            let attempt =
                send_request_with_greeting_timeout(*addr, request, FORWARD_GREETING_TIMEOUT);
            if attempt.is_ok() {
                return attempt;
            }
            refused |= matches!(&attempt, Err(e) if e.kind() == io::ErrorKind::ConnectionRefused);
            if scoped.is_none() {
                scoped = Some(attempt);
            }
        }
        let scoped = scoped.expect("addrs is never empty");
        if !refused || Instant::now() >= deadline {
            #[cfg(windows)]
            {
                return win32::broadcast_showme(kind, request);
            }
            #[cfg(not(windows))]
            {
                return scoped;
            }
        }
        std::thread::sleep(FORWARD_RETRY_INTERVAL);
    }
}

/// How long a second instance waits for a still-starting first
/// instance's server to appear before giving up (see
/// [`forward_to_instance`]). The lock-to-bind gap is normally
/// milliseconds; this only bounds the pathological case (first
/// instance alive but its server never binds) so the second launch
/// still exits promptly instead of hanging.
const FORWARD_RETRY_DEADLINE: Duration = Duration::from_secs(3);
/// Poll interval between forward retries — loopback refusal is
/// immediate, so this is the effective retry cadence.
const FORWARD_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Per-attempt greeting budget while forwarding — see
/// [`send_request_with_greeting_timeout`]. A greeting slower than
/// this is retried while another address refuses (the startup
/// race), so a merely loaded first instance still gets the file.
const FORWARD_GREETING_TIMEOUT: Duration = Duration::from_millis(500);

/// First-instance side: accepts [`ShowMeRequest`]s from second
/// instances on a background thread.
///
/// C# equivalent: `MainForm.WndProc` handling `WM_SHOWME` -> `ShowMe()`.
///
/// The UI layer should translate each request into "un-minimise,
/// foreground, then load `path` if present (with the dirty-confirm)".
/// The `autoplay`/`autoclose` flag fields are carried on the wire
/// but DELIBERATELY ignored by the receiver (a forwarded open
/// never autoplays or autocloses); `scheduler` IS acted on — a
/// forwarded `/sched` opens the scheduler for the forwarded file
/// once loaded, or for the current document when bare.

/// Shared request handler — boxed so the TCP accept loop and the
/// Windows broadcast listener can dispatch into the same UI callback.
type RequestHandler = Arc<Mutex<Box<dyn Fn(ShowMeRequest) + Send>>>;

fn boxed_handler(on_request: impl Fn(ShowMeRequest) + Send + 'static) -> RequestHandler {
    Arc::new(Mutex::new(Box::new(on_request)))
}

/// Dispatch one request through a [`RequestHandler`], recovering from a
/// poisoned mutex (a panicking earlier callback must not wedge every
/// later request — same policy as the TCP path's `catch_unwind`).
/// Windows-only: the broadcast listener's WndProc calls this directly.
#[cfg(windows)]
fn dispatch_request(handler: &RequestHandler, request: ShowMeRequest) {
    let guard = handler.lock().unwrap_or_else(|e| e.into_inner());
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (*guard)(request)));
}

pub struct InstanceServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Windows-only `WM_SHOWME`/`WM_SHOWME2` broadcast receiver — the
    /// `MainForm.WndProc` equivalent for specified<->port interop.
    #[cfg(windows)]
    broadcast: Option<win32::BroadcastListener>,
}

impl InstanceServer {
    /// Bind the fixed loopback port for `kind` and start the accept loop.
    /// Call after [`SingleInstanceGuard::try_acquire`] succeeds.
    ///
    /// On Windows this ALSO starts the `WM_SHOWME`/`WM_SHOWME2` broadcast
    /// listener (and clears `LastOpenFile`, like `Program.Main` does on
    /// first-instance start). Listener failure is degraded, not fatal:
    /// the TCP server still serves port<->port traffic.
    pub fn bind(
        kind: InstanceKind,
        on_request: impl Fn(ShowMeRequest) + Send + 'static,
    ) -> io::Result<Self> {
        let handler = boxed_handler(on_request);
        #[cfg(windows)]
        {
            // `Program.Main:41` — the first instance clears
            // `LastOpenFile` at startup so a stale hand-off from a dead
            // second instance can't replay on the next WM_SHOWME.
            // Before either listener starts, and regardless of the
            // TCP bind below: a stale value must not survive just
            // because the deterministic port was squatted.
            if kind == InstanceKind::Recorder {
                win32::write_last_open_file(Path::new(""));
                win32::write_last_open_scheduler(false);
            }
            // A squatted TCP port must not take the broadcast
            // listener down with it — `forward_to_instance`'s
            // broadcast fallback exists exactly for a first instance
            // whose TCP server failed to bind. Degrade to
            // broadcast-only; only when both transports fail is the
            // bind an error.
            let (mut server, tcp_err) =
                match Self::bind_handler(instance_addr(kind), handler.clone()) {
                    Ok(server) => (server, None),
                    Err(e) => {
                        crate::err_line!(
                            "openrecorder: instance TCP server unavailable ({e}); broadcast only"
                        );
                        (
                            InstanceServer {
                                addr: instance_addr(kind),
                                shutdown: Arc::new(AtomicBool::new(false)),
                                thread: None,
                                broadcast: None,
                            },
                            Some(e),
                        )
                    }
                };
            match win32::BroadcastListener::start(kind, handler) {
                Ok(listener) => server.broadcast = Some(listener),
                Err(e) => {
                    crate::err_line!("openrecorder: instance broadcast listener unavailable: {e}");
                    if let Some(tcp_err) = tcp_err {
                        return Err(tcp_err);
                    }
                }
            }
            return Ok(server);
        }
        #[cfg(not(windows))]
        Self::bind_handler(instance_addr(kind), handler)
    }

    /// Bind an explicit address — used by tests to get an ephemeral port.
    /// TCP only on every platform (no broadcast listener).
    pub fn bind_at(
        addr: SocketAddr,
        on_request: impl Fn(ShowMeRequest) + Send + 'static,
    ) -> io::Result<Self> {
        Self::bind_handler(addr, boxed_handler(on_request))
    }

    fn bind_handler(addr: SocketAddr, on_request: RequestHandler) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let actual = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let thread = std::thread::Builder::new()
            .name("instance-server".into())
            .spawn(move || accept_loop(listener, flag, on_request))?;
        Ok(InstanceServer {
            addr: actual,
            shutdown,
            thread: Some(thread),
            #[cfg(windows)]
            broadcast: None,
        })
    }

    /// Address this server is listening on (useful when bound to port 0).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop the accept loop and join it. Per-connection handler threads
    /// are detached, capped at [`MAX_CONCURRENT_CLIENTS`], and bounded
    /// by the I/O deadlines, so this returns
    /// promptly even with stalled clients still in flight. Idempotent;
    /// also runs on drop, though [`InstanceServer::shutdown`] is
    /// preferred so join errors surface during tests.
    pub fn shutdown(mut self) {
        self.stop_accept();
        #[cfg(windows)]
        if let Some(listener) = self.broadcast.take() {
            listener.shutdown();
        }
    }

    /// TCP half of [`InstanceServer::shutdown`] — factored so `Drop`
    /// can run it without consuming `self` (the broadcast listener's
    /// own `Drop` covers the Windows half).
    fn stop_accept(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Nudge the loop: connect and immediately close so a blocking-free
        // poll cycle observes the flag promptly even mid-accept. Only
        // when a TCP accept thread exists — a broadcast-only server's
        // `addr` names whatever squatted the port, not us.
        if self.thread.is_some() {
            let _ = TcpStream::connect(self.addr);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for InstanceServer {
    fn drop(&mut self) {
        self.stop_accept();
    }
}

/// RAII slot in the [`MAX_CONCURRENT_CLIENTS`] budget. Moved into the
/// handler thread; `Drop` releases the slot on every exit path —
/// normal completion, I/O error, spawn failure (the closure is
/// dropped), and panic unwinding — so the budget can never leak.
struct ClientSlot(Arc<AtomicUsize>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Claim one handler slot, or `None` when the budget is exhausted.
fn try_acquire_client_slot(active: &Arc<AtomicUsize>) -> Option<ClientSlot> {
    active
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n < MAX_CONCURRENT_CLIENTS).then_some(n + 1)
        })
        .ok()
        .map(|_| ClientSlot(Arc::clone(active)))
}

fn accept_loop(listener: TcpListener, shutdown: Arc<AtomicBool>, on_request: RequestHandler) {
    let active_clients = Arc::new(AtomicUsize::new(0));
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                // Flood bound: past MAX_CONCURRENT_CLIENTS concurrent
                // handlers, close immediately (before the greeting)
                // instead of spawning another thread a silent peer
                // could park for TOTAL_IO_TIMEOUT. Legitimate
                // forwards are unaffected below the cap, and the
                // shutdown nudge in `stop_accept` still works at the
                // cap — this loop polls the flag every iteration
                // regardless of whether the nudge was served.
                let Some(slot) = try_acquire_client_slot(&active_clients) else {
                    drop(stream);
                    continue;
                };
                // BSD/macOS accept() inherits O_NONBLOCK from the
                // listener — a nonblocking read would WouldBlock before
                // the client's bytes arrive, the handler would drop the
                // socket (RST), and the sender's shutdown would fail
                // with ENOTCONN. Clear it so read_to_end blocks.
                let _ = stream.set_nonblocking(false);
                // One thread per connection, bounded by the slot
                // claimed above: `handle_client` can park for up to
                // TOTAL_IO_TIMEOUT on a client that connects and
                // never writes, and this implementation is a deterministic
                // function of the public mutex name — any local process
                // could otherwise starve the accept loop and make real
                // second instances miss their greeting deadline. The
                // handle is detached on purpose: handler threads always
                // self-terminate at the I/O deadlines, so `shutdown`
                // joins only this loop and never blocks on them.
                let on_request = Arc::clone(&on_request);
                if std::thread::Builder::new()
                    .name("instance-client".into())
                    .spawn(move || {
                        // Hold the slot for the handler's whole life;
                        // dropping it (including on panic unwind)
                        // frees budget for the next connection.
                        let _slot = slot;
                        let dispatch = |req: ShowMeRequest| {
                            let guard = on_request.lock().unwrap_or_else(|e| e.into_inner());
                            (*guard)(req);
                        };
                        // A malformed or truncated request is dropped;
                        // the specified behaviour broadcast has no error channel
                        // either.
                        let _ = handle_client(stream, &dispatch);
                    })
                    .is_err()
                {
                    // Spawn failed — the closure (and `stream`) is
                    // dropped with the error, closing the connection.
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn handle_client(mut stream: TcpStream, on_request: &impl Fn(ShowMeRequest)) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    // Greeting handshake — see `send_request`. Written before any read
    // so a client that never sends still gets its proof-of-identity.
    stream.write_all(INSTANCE_GREETING)?;
    // Read at most MAX_REQUEST_BYTES + 1; the client half-closes after
    // writing so EOF terminates the read. The per-read timeout alone
    // would let a client dribble one byte per <IO_TIMEOUT and stall the
    // accept loop indefinitely — enforce a total deadline too.
    let deadline = Instant::now() + TOTAL_IO_TIMEOUT;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Oversize is rejected on size alone (InvalidData) — the test
        // `oversized_request_rejected_without_waiting_for_eof` relies on
        // this firing before any EOF/deadline wait.
        if buf.len() as u64 > MAX_REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request transfer deadline exceeded",
            ));
        }
        stream.set_read_timeout(Some(remaining.min(IO_TIMEOUT)))?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    // Decode on the raw bytes — the v2 length prefix counts bytes, so a
    // lossy UTF-8 pass here could shift offsets before parsing.
    let request = ShowMeRequest::decode(&buf);
    // `ShowMe` only fires on an actual `WM_SHOWME` message — there is
    // no payload-less trigger. This port's trigger surface is any local
    // process that can TCP-connect to the fixed loopback port, so a bare
    // connect+close (port scan, health check, stray probe) must not
    // produce a phantom bring-to-front pulse. Require the received bytes
    // to be a canonical `ShowMeRequest::encode` output: an empty buffer
    // decodes to `Default` but `Default::encode()` is `"\n\n"`, and
    // truncated/malformed/non-canonical payloads likewise fail the
    // round-trip. Every legitimate second instance sends exactly the
    // encoder's output — including `Default` (`"\n\n"`), which is the
    // launcher's entire `WM_SHOWME2` equivalent and the recorder's
    // no-arg relaunch — so real bring-to-front requests still dispatch.
    if request.encode() == buf {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_request(request)));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Windows interop — named mutex + LastOpenFile/WM_SHOWME broadcast
// ---------------------------------------------------------------------------
//
// Reference (the specification,
// the specification, the specification, and the MacroLauncher twins):
//
// - First instance: `new Mutex(true, "{GUID}")` + `WaitOne(0)`; on
//   success it clears `LastOpenFile` and runs the message loop.
// - Second instance: mutex busy -> write `LastOpenFile` =
//   `CmdArgsList[1]` (the raw `.mcr` arg, `""` otherwise) under
//   `HKCU\Software\OpenMacroRecorder`, then
//   `PostMessage(HWND_BROADCAST, WM_SHOWME)` (recorder) /
//   `WM_SHOWME2` (launcher, no registry payload) and exit 0.
// - First instance `WndProc`: on the registered message -> `ShowMe()`
//   reads `LastOpenFile` and `OpenFile`s it when non-empty.
//
// This module reproduces that protocol so this implementation and an installed
// specified exclude each other AND hand files off. This implementation keeps its
// TCP [`InstanceServer`] as well: `forward_to_instance` tries the
// socket first (port<->port is one round-trip, no broadcast storm) and
// falls back to the Win32 broadcast when no port peer answers — which
// is exactly the specified behaviour-vs-port case.

/// Encode wide units as a NUL-terminated `REG_SZ` payload.
///
/// The units are carried verbatim, never through a `String`: a
/// Windows file name may contain unpaired surrogates (legal on
/// NTFS, held by `OsString` as WTF-8), and a lossy conversion
/// would bake U+FFFD into the registry, so the receiving instance
/// would look for a different file than the one that was opened.
/// Kept outside the Windows module so the round-trip is testable
/// on every platform.
#[cfg(any(windows, test))]
pub(crate) fn reg_sz_bytes_from_wide_units(units: impl IntoIterator<Item = u16>) -> Vec<u8> {
    units
        .into_iter()
        .chain(Some(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Decode a `REG_SZ` payload back to its wide units, verbatim.
/// Trailing NUL terminators are stripped (values written by older
/// builds are plain UTF-16 text with one terminator and read back
/// exactly as before); a missing terminator and a stray odd
/// trailing byte are tolerated.
#[cfg(any(windows, test))]
pub(crate) fn wide_units_from_reg_sz_bytes(bytes: &[u8]) -> Vec<u16> {
    let mut units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    units
}

/// Encode the forwarded-`/sched` hand-off value: `"1"` when the
/// second instance asked for the scheduler, empty otherwise. The
/// broadcast protocol's path slot has no room for flags, so the
/// flag rides a sibling registry value (see
/// `win32::write_last_open_scheduler`); kept outside the Windows
/// module so the encoding is testable on every platform.
#[cfg(any(windows, test))]
pub(crate) fn scheduler_handoff_units(scheduler: bool) -> Vec<u16> {
    if scheduler {
        vec![b'1' as u16]
    } else {
        Vec::new()
    }
}

/// Decode the forwarded-`/sched` hand-off value. Only the exact
/// `"1"` the sender writes counts — a missing, empty, or foreign
/// value is no scheduler request, never a guess.
#[cfg(any(windows, test))]
pub(crate) fn scheduler_from_handoff_units(units: &[u16]) -> bool {
    units == [b'1' as u16]
}

/// Stage the broadcast hand-off pair (path slot + scheduler slot)
/// for one recorder broadcast, reporting whether BOTH values
/// landed. `write_file(true)` writes the forwarded path,
/// `write_file(false)` clears the slot; `write_scheduler` writes
/// or clears the flag slot. Each returns whether the write
/// succeeded.
///
/// The caller must post the broadcast only on `true`: the two
/// values are separate registry writes with no transaction, so
/// posting after a failed or partial stage would make the
/// receiver consume a stale path and/or a stale `"1"` left by an
/// earlier hand-off — loading the wrong file or opening the
/// scheduler unasked — while the second instance exits 0.
///
/// Order matters for the same reason: the flag slot is
/// invalidated first, so no intermediate state pairs a leftover
/// `"1"` with the new path (a concurrent broadcast's receiver
/// reading mid-stage sees no scheduler request, never a spurious
/// one), and the requested flag is written last. On any failure
/// both slots are cleared best-effort, so a later bare broadcast
/// cannot resurrect half of this hand-off either. Kept outside
/// the Windows module so the sequence is testable everywhere.
#[cfg(any(windows, test))]
pub(crate) fn stage_broadcast_handoff(
    scheduler: bool,
    mut write_scheduler: impl FnMut(bool) -> bool,
    mut write_file: impl FnMut(bool) -> bool,
) -> bool {
    let staged =
        write_scheduler(false) && write_file(true) && (!scheduler || write_scheduler(true));
    if !staged {
        let _ = write_scheduler(false);
        let _ = write_file(false);
    }
    staged
}

#[cfg(windows)]
mod win32 {
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{channel, Sender};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0,
        WAIT_TIMEOUT, WPARAM,
    };
    use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
        SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, HWND_BROADCAST, MSG, WINDOW_EX_STYLE,
        WM_CLOSE, WM_DESTROY, WM_NCCREATE, WNDCLASSW, WNDCLASS_STYLES, WS_OVERLAPPED,
    };

    use super::{
        dispatch_request, reg_sz_bytes_from_wide_units, scheduler_from_handoff_units,
        scheduler_handoff_units, stage_broadcast_handoff, wide_units_from_reg_sz_bytes,
        AcquireError, InstanceKind, RequestHandler, ShowMeRequest,
    };

    /// `HKCU\Software\OpenMacroRecorder` — same subkey
    /// `settings_store` uses for the E1 import/export.
    const REGISTRY_SUBKEY: &str = r"Software\OpenMacroRecorder";
    const LAST_OPEN_FILE: &str = "LastOpenFile";
    /// Sibling hand-off value carrying a forwarded `/sched` over
    /// the broadcast fallback (`"1"` or empty — see
    /// [`scheduler_handoff_units`]). The path slot alone cannot
    /// express it, and a broadcast second instance exits 0, so
    /// without this slot the scheduler request was silently
    /// dropped whenever the TCP forward never answered.
    const LAST_OPEN_SCHEDULER: &str = "LastOpenFileScheduler";

    /// Window class for the hidden broadcast-receiver window. One per
    /// process is enough — a process is either the recorder or the
    /// launcher, never both.
    const LISTENER_CLASS: &str = "OpenRecorderInstanceListener";

    // `Marshal.GetHINSTANCE(Assembly.GetExecutingAssembly()...)` —
    // `GetModuleHandleW(NULL)` returns the exe's own HMODULE. The
    // engine's `windows` feature set does not include
    // `Win32::System::LibraryLoader`, so kernel32 is declared directly
    // (same pattern as `backends/windows/mod.rs`).
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lpmodulename: PCWSTR) -> isize;
    }

    fn exe_hinstance() -> HINSTANCE {
        // SAFETY: NULL module name = the process's own executable module.
        unsafe { HINSTANCE(GetModuleHandleW(PCWSTR::null()) as *mut _) }
    }

    /// NUL-terminated UTF-16 for Win32 string parameters (`PCWSTR`).
    fn widez(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ---------------- named mutex ----------------

    /// `new Mutex(initiallyOwned: true, name)` + `WaitOne(0)` —
    /// `Ok(handle)` when this process now owns the specified named mutex
    /// (`Program.mutex`), `AlreadyRunning` when the specified behaviour or
    /// another port instance holds it, `Io` on API failure.
    pub fn acquire_mutex(kind: InstanceKind) -> Result<HANDLE, AcquireError> {
        let name = widez(kind.mutex_name());
        // SAFETY: `name` is NUL-terminated and outlives the call; the
        // kernel copies the name. `bInitialOwner=true` mirrors the specified
        // `new Mutex(true, ...)` — combined with the immediate
        // `WaitForSingleObject(0)` it is equivalent to `WaitOne(0)`.
        let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }
            .map_err(|e| AcquireError::Io(io::Error::other(e)))?;
        // SAFETY: `handle` is a live mutex handle.
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            // WAIT_ABANDONED = previous owner died without releasing —
            // .NET surfaces the same as a successful WaitOne.
            Ok(handle)
        } else {
            // SAFETY: we close the handle we just created; we never
            // owned the mutex in either failure case.
            unsafe {
                let _ = CloseHandle(handle);
            }
            if wait == WAIT_TIMEOUT {
                Err(AcquireError::AlreadyRunning)
            } else {
                Err(AcquireError::Io(io::Error::new(
                    io::ErrorKind::Other,
                    format!("WaitForSingleObject returned unexpected status {wait:?}"),
                )))
            }
        }
    }

    /// `mutex.ReleaseMutex()` + `CloseHandle` — the Drop half of
    /// [`acquire_mutex`]. Release failure is ignored: process exit
    /// releases the mutex anyway (same abandonment semantics as C#).
    pub fn release_mutex(handle: HANDLE) {
        // SAFETY: `handle` came from `acquire_mutex` and is closed once.
        unsafe {
            let _ = ReleaseMutex(handle);
            let _ = CloseHandle(handle);
        }
    }

    // ---------------- LastOpenFile registry hand-off ----------------

    /// Write the hand-off path as a `REG_SZ`, an empty path
    /// clearing the slot (the first-instance startup clear). The
    /// path's wide units go to the registry verbatim via
    /// `encode_wide`, so a name holding unpaired surrogates
    /// survives the hand-off instead of being mangled to U+FFFD.
    /// Returns whether the write landed — the broadcast sender
    /// must not post over a failed write, or the receiver would
    /// consume whatever stale path the slot still holds.
    pub fn write_last_open_file(value: &Path) -> bool {
        write_registry_sz(
            LAST_OPEN_FILE,
            value.as_os_str().encode_wide().collect::<Vec<u16>>(),
        )
    }

    /// Write the forwarded-`/sched` hand-off slot. Called on
    /// EVERY recorder broadcast (and cleared at first-instance
    /// startup), so a stale `"1"` from a dead second instance
    /// cannot replay on a later plain bring-to-front. Returns
    /// whether the write landed, like [`write_last_open_file`].
    pub fn write_last_open_scheduler(scheduler: bool) -> bool {
        write_registry_sz(LAST_OPEN_SCHEDULER, scheduler_handoff_units(scheduler))
    }

    fn write_registry_sz(name: &str, units: Vec<u16>) -> bool {
        let Ok((key, _)) =
            winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).create_subkey(REGISTRY_SUBKEY)
        else {
            return false;
        };
        let raw = winreg::RegValue {
            bytes: reg_sz_bytes_from_wide_units(units),
            vtype: winreg::enums::REG_SZ,
        };
        key.set_raw_value(name, &raw).is_ok()
    }

    /// Read the hand-off path back — `None` for a missing, empty,
    /// or non-string value (no open, plain bring-to-front). The
    /// stored units are rebuilt with `OsString::from_wide`, never
    /// through a lossy `String`, so unpaired surrogates in the
    /// name reach the receiver intact. Plain-text values written
    /// by older builds are ordinary UTF-16 `REG_SZ` and read back
    /// unchanged.
    fn read_last_open_file() -> Option<PathBuf> {
        let units = read_registry_sz_units(LAST_OPEN_FILE)?;
        if units.is_empty() {
            None
        } else {
            Some(PathBuf::from(OsString::from_wide(&units)))
        }
    }

    /// Consume the forwarded-`/sched` hand-off slot: read it and
    /// clear it, so one broadcast's scheduler request cannot
    /// replay on the next plain bring-to-front (whose sender
    /// rewrites the slot anyway, but a sender that only writes
    /// the path slot must not resurrect it either).
    fn take_last_open_scheduler() -> bool {
        let units = read_registry_sz_units(LAST_OPEN_SCHEDULER);
        if units.is_some() {
            write_last_open_scheduler(false);
        }
        units.is_some_and(|units| scheduler_from_handoff_units(&units))
    }

    fn read_registry_sz_units(name: &str) -> Option<Vec<u16>> {
        let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .open_subkey(REGISTRY_SUBKEY)
            .ok()?;
        let raw = key.get_raw_value(name).ok()?;
        if raw.vtype != winreg::enums::REG_SZ && raw.vtype != winreg::enums::REG_EXPAND_SZ {
            return None;
        }
        Some(wide_units_from_reg_sz_bytes(&raw.bytes))
    }

    // ---------------- second-instance broadcast ----------------

    /// The C# second-instance tail (`Program.Main`): write
    /// `LastOpenFile` (recorder only — the launcher posts a bare
    /// `WM_SHOWME2`) then `PostMessage(HWND_BROADCAST, registered_msg)`.
    pub fn broadcast_showme(kind: InstanceKind, request: &ShowMeRequest) -> io::Result<()> {
        if kind == InstanceKind::Recorder {
            // C# stores `CmdArgsList[1]` verbatim — our `request.path`
            // is that raw arg (or absent -> `""`), except a relative
            // spelling arrives absolutized against the forwarding
            // process's cwd so the receiver opens the same file.
            // The path slot cannot express `/sched`; without the
            // sibling slot this fallback silently dropped a
            // scheduler request the TCP path would have honoured,
            // after this process exits 0. Both slots are staged
            // through the checked sequence: posting after a failed
            // or partial write would hand the receiver a stale
            // path and/or stale scheduler flag instead, so a
            // failed stage errors out (non-zero exit) unposted.
            let path = request.path.as_deref().unwrap_or(Path::new(""));
            let staged =
                stage_broadcast_handoff(request.scheduler, write_last_open_scheduler, |present| {
                    write_last_open_file(if present { path } else { Path::new("") })
                });
            if !staged {
                return Err(io::Error::other(
                    "could not stage the broadcast hand-off values",
                ));
            }
        }
        let name = match kind {
            InstanceKind::Recorder => "WM_SHOWME",
            InstanceKind::Launcher => "WM_SHOWME2",
        };
        let wide = widez(name);
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        // `RegisterWindowMessage` returns the same id every process in
        // the session gets for the same string — that IS the protocol.
        let msg = unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) };
        if msg == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `HWND_BROADCAST` (0xFFFF) is the documented broadcast
        // target; wParam/lParam are unused by both WndProc handlers.
        unsafe { PostMessageW(Some(HWND_BROADCAST), msg, WPARAM(0), LPARAM(0)) }
            .map_err(io::Error::other)
    }

    // ---------------- first-instance broadcast listener ----------------

    /// Per-window context stored in `GWLP_USERDATA` — mirrors what the
    /// `WndProc` closure captures (the message id + app kind).
    struct ListenerCtx {
        show_msg: u32,
        kind: InstanceKind,
        on_request: RequestHandler,
    }

    impl ListenerCtx {
        /// `MainForm.ShowMe` / launcher `ShowMe` reduced to a request:
        /// recorder reads `LastOpenFile` (empty -> plain bring-to-front,
        /// exactly the specified `IsNullOrEmpty` branch) plus the
        /// forwarded-`/sched` slot; the launcher carries
        /// no payload (`WM_SHOWME2` has none either).
        fn make_request(&self) -> ShowMeRequest {
            match self.kind {
                InstanceKind::Recorder => ShowMeRequest {
                    path: read_last_open_file(),
                    scheduler: take_last_open_scheduler(),
                    ..ShowMeRequest::default()
                },
                InstanceKind::Launcher => ShowMeRequest::default(),
            }
        }
    }

    /// Hidden top-level window + message loop on a dedicated thread —
    /// the implementation of `MainForm.WndProc`'s `WM_SHOWME`/`WM_SHOWME2` branch.
    /// A *top-level* (never shown) window is required: `HWND_BROADCAST`
    /// does not reach `HWND_MESSAGE`-parented message-only windows.
    pub struct BroadcastListener {
        /// `HWND` as `usize` — raw pointers are `!Send`, and the handle
        /// only crosses the thread boundary once at startup.
        hwnd: usize,
        thread: Option<JoinHandle<()>>,
    }

    impl BroadcastListener {
        /// Register the window class (once per process), create the
        /// hidden window on a new thread and hand its `HWND` back.
        pub fn start(kind: InstanceKind, on_request: RequestHandler) -> io::Result<Self> {
            let (tx, rx) = channel::<io::Result<usize>>();
            let thread = std::thread::Builder::new()
                .name("instance-broadcast".into())
                .spawn(move || listener_main(kind, on_request, tx))
                .map_err(io::Error::other)?;
            // The window is created before the message loop starts, so
            // the sender resolves quickly; the timeout only guards a
            // wedged thread (class registration cannot block).
            let hwnd = rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|e| io::Error::new(io::ErrorKind::TimedOut, e))??;
            Ok(BroadcastListener {
                hwnd,
                thread: Some(thread),
            })
        }

        /// `WM_CLOSE` -> `DestroyWindow` -> `WM_DESTROY` -> `PostQuitMessage`
        /// ends the message loop; then join the thread.
        pub fn shutdown(mut self) {
            // SAFETY: `hwnd` was created by `start` and the listener
            // thread owns it; posting WM_CLOSE is the standard close.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    impl Drop for BroadcastListener {
        fn drop(&mut self) {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn listener_main(
        kind: InstanceKind,
        on_request: RequestHandler,
        tx: Sender<io::Result<usize>>,
    ) {
        let result = create_listener_window(kind, on_request);
        // `io::Error` is not `Clone`, so split the outcome: the parent
        // gets the error verbatim, the loop still gets the `HWND`.
        let (send, hwnd) = match result {
            Ok(hwnd) => (Ok(hwnd.0 as usize), Some(hwnd)),
            Err(e) => (Err(e), None),
        };
        let _ = tx.send(send);
        if let Some(hwnd) = hwnd {
            message_loop(hwnd);
        }
    }

    fn create_listener_window(kind: InstanceKind, on_request: RequestHandler) -> io::Result<HWND> {
        static REGISTER_CLASS: std::sync::Once = std::sync::Once::new();
        REGISTER_CLASS.call_once(|| unsafe {
            let class_w = widez(LISTENER_CLASS);
            let wc = WNDCLASSW {
                style: WNDCLASS_STYLES(0),
                lpfnWndProc: Some(listener_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: exe_hinstance(),
                hIcon: Default::default(),
                hCursor: Default::default(),
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: PCWSTR(class_w.as_ptr()),
            };
            // Atom 0 + ERROR_CLASS_ALREADY_EXISTS is fine (a second
            // listener kind in tests); any other failure surfaces when
            // CreateWindowExW can't find the class.
            let _ = RegisterClassW(&wc);
        });

        let show_msg = {
            let name = match kind {
                InstanceKind::Recorder => "WM_SHOWME",
                InstanceKind::Launcher => "WM_SHOWME2",
            };
            let wide = widez(name);
            // SAFETY: `wide` is NUL-terminated and outlives the call.
            unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
        };
        if show_msg == 0 {
            return Err(io::Error::last_os_error());
        }

        let ctx_ptr = Box::into_raw(Box::new(ListenerCtx {
            show_msg,
            kind,
            on_request,
        }));
        let class_w = widez(LISTENER_CLASS);
        let title_w = widez("openrecorder instance listener");
        // SAFETY: all strings NUL-terminated and alive for the call;
        // `ctx_ptr` ownership moves into GWLP_USERDATA via lpCreateParams
        // on success, or is reclaimed below on failure.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None, // top-level (not HWND_MESSAGE) so broadcasts arrive
                None,
                Some(exe_hinstance()),
                Some(ctx_ptr as *const core::ffi::c_void),
            )
        };
        match hwnd {
            Ok(hwnd) => Ok(hwnd),
            Err(e) => {
                // Reclaim the context — no window will ever reference it.
                unsafe {
                    drop(Box::from_raw(ctx_ptr));
                }
                Err(io::Error::other(e))
            }
        }
    }

    /// `GetMessageW`/`DispatchMessageW` pump until `WM_QUIT`
    /// (`PostQuitMessage` from `WM_DESTROY`).
    fn message_loop(hwnd: HWND) {
        let mut msg = MSG::default();
        loop {
            // SAFETY: `msg` is a valid out-pointer; 0 = WM_QUIT, <0 =
            // API error — both end the loop.
            let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if r.0 <= 0 {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // Reclaim the listener context and destroy the window.
        // SAFETY: userdata was set exactly once from lpCreateParams.
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if ptr != 0 {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr as *mut ListenerCtx));
            }
            let _ = DestroyWindow(hwnd);
        }
    }

    /// `MainForm.WndProc` — the registered `WM_SHOWME`/`WM_SHOWME2`
    /// arrives here via `DispatchMessageW`; everything else goes to
    /// `DefWindowProcW` (which turns `WM_CLOSE` into `DestroyWindow`).
    unsafe extern "system" fn listener_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            // SAFETY: lParam is a valid CREATESTRUCTW during NCCREATE.
            let cs = lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !cs.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
        } else if msg == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        } else {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if ptr != 0 {
                // SAFETY: userdata is the ListenerCtx boxed in
                // create_listener_window; it lives until message_loop
                // reclaims it after WM_QUIT.
                let ctx = &*(ptr as *const ListenerCtx);
                if msg == ctx.show_msg {
                    let request = ctx.make_request();
                    dispatch_request(&ctx.on_request, request);
                    return LRESULT(0);
                }
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration as StdDuration;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-single-instance-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn guard_acquire_release_semantics() {
        let dir = temp_dir("guard");
        let path = dir.join("instance.lock");

        let g1 = SingleInstanceGuard::try_acquire_at(InstanceKind::Recorder, &path).unwrap();
        // Second acquire on the same file fails while the first lives.
        match SingleInstanceGuard::try_acquire_at(InstanceKind::Recorder, &path) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        // A different kind uses a different file name via try_acquire_in,
        // but at the same explicit path it is still the same lock — check
        // kind-level separation instead.
        let dir2 = temp_dir("guard-kind");
        let rec = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir2).unwrap();
        // Recorder and launcher coexist (different mutexes in C# too).
        let _launcher = SingleInstanceGuard::try_acquire_in(InstanceKind::Launcher, &dir2).unwrap();
        drop(rec);

        // After drop the lock is released and can be re-acquired.
        drop(g1);
        let g3 = SingleInstanceGuard::try_acquire_at(InstanceKind::Recorder, &path).unwrap();
        drop(g3);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn guard_different_paths_independent() {
        let d1 = temp_dir("indep-a");
        let d2 = temp_dir("indep-b");
        let _g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &d1).unwrap();
        let _g2 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &d2).unwrap();
        let _ = std::fs::remove_dir_all(&d1);
        let _ = std::fs::remove_dir_all(&d2);
    }

    /// The unlink/recreate race guard: after the lock file is
    /// replaced, the locked fd no longer names the file at `path`, so
    /// `acquire_file_lock` retries instead of holding an orphan flock
    /// a second launch would never see.
    #[cfg(unix)]
    #[test]
    fn locked_file_is_current_detects_replacement() {
        let dir = temp_dir("lock-replaced");
        let path = dir.join("instance.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        assert!(locked_file_is_current(&file, &path));
        // Replace the path with a fresh inode (cleaner/sync tool).
        std::fs::remove_file(&path).unwrap();
        assert!(!locked_file_is_current(&file, &path), "missing path");
        std::fs::write(&path, b"").unwrap();
        assert!(
            !locked_file_is_current(&file, &path),
            "recreated path is a different inode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deleting and recreating the lock FILE while the first
    /// instance lives must not admit a second instance: the flock
    /// on the orphaned inode is invisible to a launch that locks
    /// the fresh file, so exclusion also rests on the per-kind
    /// lock directory, which a file-level cleaner/sync does not
    /// replace.
    #[cfg(unix)]
    #[test]
    fn guard_survives_lock_file_replacement() {
        let dir = temp_dir("lock-file-replaced");
        let _g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir).unwrap();
        let path = dir.join("recorder.instance.lock");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"").unwrap();
        match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        // Playback lock gets the same protection.
        let _p1 = SingleInstanceGuard::try_acquire_playback_in(&dir).unwrap();
        let ppath = dir.join("playback.instance.lock");
        std::fs::remove_file(&ppath).unwrap();
        match SingleInstanceGuard::try_acquire_playback_in(&dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lock path that is not a regular file (symlink to a device)
    /// cannot exclude a second instance — flock on `/dev/null`
    /// succeeds per-open — so acquisition reports `Io` and the
    /// caller takes its degraded forward-first path instead of
    /// running silently unguarded.
    #[cfg(unix)]
    #[test]
    fn guard_rejects_non_regular_lock_file() {
        match SingleInstanceGuard::try_acquire_at(InstanceKind::Recorder, Path::new("/dev/null")) {
            Err(AcquireError::Io(e)) => {
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
            }
            other => panic!("expected Io, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn playback_lock_conflicts_with_itself() {
        let dir = temp_dir("playback");
        let g1 = SingleInstanceGuard::try_acquire_playback_in(&dir).unwrap();
        // A second headless playback in the same config dir refuses.
        match SingleInstanceGuard::try_acquire_playback_in(&dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        // Same lock at the explicit path.
        let path = dir.join("playback.instance.lock");
        match SingleInstanceGuard::try_acquire_playback_at(&path) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        drop(g1);
        // Released on drop — the next --play may run.
        let g2 = SingleInstanceGuard::try_acquire_playback_in(&dir).unwrap();
        drop(g2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_lock_coexists_with_recorder_and_launcher_locks() {
        // The whole point of a separate lock file: a --play run must not
        // be blocked by (or block) the running UI instance.
        let dir = temp_dir("playback-coexist");
        let _rec = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir).unwrap();
        let _launcher = SingleInstanceGuard::try_acquire_in(InstanceKind::Launcher, &dir).unwrap();
        let _play = SingleInstanceGuard::try_acquire_playback_in(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_client_roundtrip() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            tx.send(req).unwrap();
        })
        .unwrap();
        let addr = server.addr();

        send_request(
            addr,
            &ShowMeRequest {
                path: Some("/tmp/macro.mcr".into()),
                autoplay: true,
                autoclose: false,
                scheduler: true,
            },
        )
        .unwrap();

        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(got.path.as_deref(), Some(Path::new("/tmp/macro.mcr")));
        assert!(got.autoplay);
        assert!(!got.autoclose);
        assert!(got.scheduler);
        server.shutdown();
    }

    #[test]
    fn server_empty_request_is_plain_showme() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            tx.send(req).unwrap();
        })
        .unwrap();
        send_request(server.addr(), &ShowMeRequest::default()).unwrap();
        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(got, ShowMeRequest::default());
        server.shutdown();
    }

    #[test]
    fn request_encode_decode_roundtrip() {
        let req = ShowMeRequest {
            path: Some("C:\\macros\\a b.mcr".into()),
            autoplay: true,
            autoclose: true,
            scheduler: false,
        };
        assert_eq!(ShowMeRequest::decode(&req.encode()), req);
        assert_eq!(ShowMeRequest::decode(b"\n\n"), ShowMeRequest::default());
    }

    #[test]
    fn request_paths_with_special_chars_roundtrip() {
        for path in [
            "/tmp/with space.mcr",
            "/tmp/with\nnewline.mcr",
            "/tmp/trailing\r.mcr",
            "/tmp/embedded\r\ncrlf.mcr",
            "/tmp/quo\"te.mcr",
            "/tmp/ünïcode ✓.mcr",
        ] {
            let req = ShowMeRequest {
                path: Some(path.into()),
                autoplay: true,
                autoclose: false,
                scheduler: true,
            };
            let decoded = ShowMeRequest::decode(&req.encode());
            assert_eq!(decoded, req, "path {path:?} corrupted on the wire");
        }
    }

    #[test]
    fn request_v2_only_when_path_needs_it() {
        // Ordinary paths keep the legacy `path\nflags\n` layout so a
        // pre-v2 server still understands them.
        let plain = ShowMeRequest {
            path: Some("/tmp/plain.mcr".into()),
            autoplay: false,
            autoclose: false,
            scheduler: false,
        };
        assert_eq!(plain.encode(), b"/tmp/plain.mcr\n\n");
        // A newline forces the length-prefixed layout.
        let weird = ShowMeRequest {
            path: Some("/tmp/a\nb.mcr".into()),
            ..plain.clone()
        };
        assert!(weird.encode().starts_with(b"openrecorder-instance-v2\n"));
    }

    #[cfg(unix)]
    #[test]
    fn show_me_non_utf8_path_roundtrips_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/bad-\xff-name.mcr".to_vec(),
        ));
        let req = ShowMeRequest {
            path: Some(path.clone()),
            autoplay: true,
            ..ShowMeRequest::default()
        };
        let decoded = ShowMeRequest::decode(&req.encode());
        assert_eq!(decoded.path, Some(path));
        assert!(decoded.autoplay);
    }

    #[test]
    fn decode_accepts_legacy_layout() {
        // What a pre-v2 client still sends: `path\nflags\n`.
        let decoded = ShowMeRequest::decode(b"C:\\macros\\x.mcr\nautoplay,scheduler\n");
        assert_eq!(
            decoded.path.as_deref(),
            Some(Path::new("C:\\macros\\x.mcr"))
        );
        assert!(decoded.autoplay && decoded.scheduler && !decoded.autoclose);
    }

    #[test]
    fn decode_v2_malformed_falls_back_to_default() {
        let cases: &[&[u8]] = &[
            b"openrecorder-instance-v2\n",                        // no fields
            b"openrecorder-instance-v2\nflags\n",                 // no len line
            b"openrecorder-instance-v2\nflags\nnotanumber\npath", // bad len
            b"openrecorder-instance-v2\nflags\n99\nshort",        // len > bytes
        ];
        for buf in cases {
            assert_eq!(ShowMeRequest::decode(buf), ShowMeRequest::default());
        }
    }

    #[test]
    fn server_client_roundtrip_special_paths() {
        for path in ["/tmp/a b.mcr", "/tmp/a\nb.mcr", "/tmp/a\rb.mcr"] {
            let (tx, rx) = mpsc::channel();
            let server =
                InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
                    tx.send(req).unwrap();
                })
                .unwrap();
            send_request(
                server.addr(),
                &ShowMeRequest {
                    path: Some(path.into()),
                    autoplay: false,
                    autoclose: true,
                    scheduler: false,
                },
            )
            .unwrap();
            let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
            assert_eq!(got.path.as_deref(), Some(Path::new(path)));
            assert!(got.autoclose && !got.autoplay && !got.scheduler);
            server.shutdown();
        }
    }

    #[test]
    fn port_is_deterministic_and_in_dynamic_range() {
        let p1 = port_for_mutex(RECORDER_MUTEX_NAME);
        let p2 = port_for_mutex(RECORDER_MUTEX_NAME);
        assert_eq!(p1, p2);
        assert!((49152..=65535).contains(&p1));
        // Recorder and launcher should (very likely) differ.
        assert_ne!(p1, port_for_mutex(LAUNCHER_MUTEX_NAME));
        // The scoped port is deterministic for a fixed scope too.
        let s1 = port_for_mutex_scoped(RECORDER_MUTEX_NAME, "uid:1000");
        let s2 = port_for_mutex_scoped(RECORDER_MUTEX_NAME, "uid:1000");
        assert_eq!(s1, s2);
        assert!((49152..=65535).contains(&s1));
        assert_ne!(s1, port_for_mutex_scoped(LAUNCHER_MUTEX_NAME, "uid:1000"));
    }

    /// AC24 cross-session leak: two OS users must never share a
    /// loopback port for the same kind, and an empty scope reproduces
    /// the legacy mutex-name-only build (the forward fallback target).
    #[test]
    fn port_scoped_differs_across_users() {
        let alice = port_for_mutex_scoped(RECORDER_MUTEX_NAME, "uid:1000");
        let bob = port_for_mutex_scoped(RECORDER_MUTEX_NAME, "uid:1001");
        assert_ne!(alice, bob);
        assert_ne!(alice, port_for_mutex(RECORDER_MUTEX_NAME));
        assert_eq!(
            port_for_mutex_scoped(RECORDER_MUTEX_NAME, ""),
            port_for_mutex(RECORDER_MUTEX_NAME)
        );
    }

    /// The live address uses the current config-dir scope.
    #[test]
    fn instance_addr_uses_current_user_scope() {
        assert_eq!(
            instance_addr(InstanceKind::Recorder).port(),
            port_for_mutex_scoped(RECORDER_MUTEX_NAME, &port_scope())
        );
        assert!(!port_scope().is_empty(), "config dir / uid must resolve");
        #[cfg(unix)]
        assert!(!user_scope().is_empty(), "uid must resolve");
    }

    /// A second instance launched during an upgrade still reaches an
    /// old build that only listens on the legacy mutex-name-only build:
    /// `forward_to_instance` falls back to it when the scoped port has
    /// no listener. Skipped when the legacy port is already bound (a
    /// real instance is running on this machine).
    #[test]
    fn forward_falls_back_to_legacy_port() {
        use std::sync::mpsc::channel;
        let addr = legacy_instance_addr(InstanceKind::Recorder);
        let (tx, rx) = channel();
        let server = match InstanceServer::bind_at(addr, move |req| {
            let _ = tx.send(req);
        }) {
            Ok(server) => server,
            Err(_) => return, // legacy port busy — a real instance owns it
        };
        let req = ShowMeRequest {
            path: Some(PathBuf::from("C:\\legacy\\fallback.mcr")),
            autoplay: false,
            autoclose: false,
            scheduler: false,
        };
        forward_to_instance(InstanceKind::Recorder, &req).unwrap();
        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(
            got.path.as_deref(),
            Some(Path::new("C:\\legacy\\fallback.mcr"))
        );
        server.shutdown();
    }

    /// Drain whatever a fake peer sends after the greeting exchange.
    /// The peer drops/half-closes (or stays silent) so the read
    /// terminates; a read timeout is the safety net.
    fn read_all_peer(stream: &mut TcpStream) -> Vec<u8> {
        stream
            .set_read_timeout(Some(StdDuration::from_secs(10)))
            .unwrap();
        let mut received = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => received.extend_from_slice(&chunk[..n]),
            }
        }
        received
    }

    /// A foreign service occupying this implementation sends a garbage greeting:
    /// `send_request` must error and must NOT write request bytes —
    /// this implementation-collision safety `send_request`'s docs promise.
    #[test]
    fn send_request_rejects_garbage_greeting_without_writing() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Wrong greeting at the right length so the client's
            // `read_exact` completes and the comparison fails.
            stream
                .write_all(&vec![b'X'; INSTANCE_GREETING.len()])
                .unwrap();
            stream.flush().unwrap();
            // A correct client drops the socket here (EOF); collect
            // anything that arrives before then — it must be nothing.
            let received = read_all_peer(&mut stream);
            tx.send(received).unwrap();
        });

        let err = send_request(
            addr,
            &ShowMeRequest {
                path: Some("/tmp/should-never-arrive.mcr".into()),
                autoplay: true,
                ..ShowMeRequest::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let received = rx.recv_timeout(StdDuration::from_secs(10)).unwrap();
        assert!(
            received.is_empty(),
            "client wrote {received:?} after a bad greeting"
        );
        server.join().unwrap();
    }

    /// Same guarantee when the peer accepts TCP but never greets at
    /// all: the client's greeting read times out (IO_TIMEOUT) and no
    /// request bytes are written.
    #[test]
    fn send_request_no_greeting_errors_without_writing() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Send nothing; just observe what the client writes.
            let received = read_all_peer(&mut stream);
            tx.send(received).unwrap();
        });

        let err = send_request(addr, &ShowMeRequest::default()).unwrap_err();
        // SO_RCVTIMEO surfaces as WouldBlock on most platforms,
        // TimedOut on some — either way the greeting read failed.
        // UnexpectedEof is also valid: the fake peer's 10s read window
        // races the client's TOTAL_IO_TIMEOUT deadline, so whichever
        // fires first (peer drop vs deadline) may surface.
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof
            ),
            "unexpected error kind: {err:?}"
        );

        let received = rx.recv_timeout(StdDuration::from_secs(15)).unwrap();
        assert!(
            received.is_empty(),
            "client wrote {received:?} without a greeting"
        );
        server.join().unwrap();
    }

    /// A request larger than `MAX_REQUEST_BYTES` is rejected on size
    /// alone — the server must NOT wait for the client's half-close/EOF
    /// before erroring (a stalled client cannot park the accept loop).
    #[test]
    fn oversized_request_rejected_without_waiting_for_eof() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let (result_tx, result_rx) = mpsc::channel();
        let (dispatch_tx, dispatch_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let result = handle_client(stream, &move |req| {
                let _ = dispatch_tx.send(req);
            });
            result_tx.send(result).unwrap();
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(StdDuration::from_secs(10)))
            .unwrap();
        // Consume the greeting like a real client would.
        let mut greeting = vec![0u8; INSTANCE_GREETING.len()];
        client.read_exact(&mut greeting).unwrap();
        assert_eq!(greeting, INSTANCE_GREETING);

        // Write more than the cap — one byte over is enough — but do
        // NOT half-close: EOF never arrives, so a correct server must
        // reject purely on the buffered size.
        let payload = vec![b'x'; (MAX_REQUEST_BYTES + 1) as usize];
        client.write_all(&payload).unwrap();
        client.flush().unwrap();

        // Correct behaviour errors in milliseconds; waiting for the
        // EOF/total deadline would take ~TOTAL_IO_TIMEOUT (10s), so a
        // 5s receive bound distinguishes the two.
        let result = result_rx
            .recv_timeout(StdDuration::from_secs(5))
            .expect("server did not reject the oversized request promptly");
        assert!(result.is_err(), "oversized request was accepted");
        // And the callback must never have run.
        assert!(matches!(
            dispatch_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected)
        ));
        server.join().unwrap();
    }

    /// Client-side mirror of the server cap: `send_request` rejects an
    /// oversized request BEFORE connecting, so the caller sees
    /// `InvalidData` instead of a misleading `Ok(())` for bytes the
    /// server would drop. The closed port proves the check fires
    /// pre-connect — without it the error would be `ConnectionRefused`
    /// (the control assertion pins this implementation really is closed).
    #[test]
    fn send_request_rejects_oversized_request_before_connecting() {
        let addr = {
            let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
            listener.local_addr().unwrap()
        }; // listener dropped — nothing listens on `addr` now.
        let oversized = ShowMeRequest {
            path: Some(PathBuf::from("x".repeat((MAX_REQUEST_BYTES + 1) as usize))),
            ..ShowMeRequest::default()
        };
        let err = send_request(addr, &oversized).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // Control: a normal-sized request to the same dead port fails
        // at connect, proving the oversized error came from the size
        // check and not from the network.
        let err = send_request(addr, &ShowMeRequest::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    /// A peer that dribbles the greeting one byte at a time (each gap
    /// well under IO_TIMEOUT) must still complete the handshake — the
    /// total-deadline read loop accepts slow-but-steady bytes, while a
    /// peer that never finishes is cut off at TOTAL_IO_TIMEOUT.
    #[test]
    fn send_request_accepts_dribbled_greeting() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // One byte every 50ms — 31 bytes ≈ 1.6s total, far above a
            // single read's patience but under the total deadline.
            for b in INSTANCE_GREETING {
                stream.write_all(&[*b]).unwrap();
                stream.flush().unwrap();
                std::thread::sleep(StdDuration::from_millis(50));
            }
            let received = read_all_peer(&mut stream);
            tx.send(received).unwrap();
        });

        send_request(
            addr,
            &ShowMeRequest {
                path: Some("/tmp/dribble.mcr".into()),
                ..ShowMeRequest::default()
            },
        )
        .unwrap();

        let received = rx.recv_timeout(StdDuration::from_secs(10)).unwrap();
        assert_eq!(
            ShowMeRequest::decode(&received).path.as_deref(),
            Some(Path::new("/tmp/dribble.mcr"))
        );
        server.join().unwrap();
    }

    /// Regression for the wave-38 per-connection-thread fix: a client
    /// that connects and never sends parks its own handler thread for up
    /// to `TOTAL_IO_TIMEOUT`, but the accept loop must keep serving —
    /// a normal `send_request` roundtrip right behind it completes in
    /// milliseconds. Before the fix the serial accept loop would block
    /// the roundtrip for ~TOTAL_IO_TIMEOUT (10s).
    #[test]
    fn stalled_client_does_not_block_later_roundtrip() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            tx.send(req).unwrap();
        })
        .unwrap();

        // Connect and send NOTHING — the server writes the greeting then
        // blocks in `read` until TOTAL_IO_TIMEOUT. Keep the socket open
        // for the whole roundtrip below.
        let mut stalled = TcpStream::connect(server.addr()).unwrap();
        stalled
            .set_read_timeout(Some(StdDuration::from_secs(10)))
            .unwrap();
        // Consume the greeting like a real client would (optional — the
        // point is only that the connection stays open and silent).
        let mut greeting = vec![0u8; INSTANCE_GREETING.len()];
        stalled.read_exact(&mut greeting).unwrap();
        assert_eq!(greeting, INSTANCE_GREETING);

        let start = std::time::Instant::now();
        send_request(
            server.addr(),
            &ShowMeRequest {
                path: Some("/tmp/behind-stalled.mcr".into()),
                autoplay: false,
                autoclose: false,
                scheduler: false,
            },
        )
        .unwrap();
        let elapsed = start.elapsed();
        // Well under TOTAL_IO_TIMEOUT: a serial accept loop would stall
        // this for ~10s while the silent client held the loop.
        assert!(
            elapsed < StdDuration::from_secs(5),
            "roundtrip took {elapsed:?} behind a stalled client"
        );

        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(
            got.path.as_deref(),
            Some(Path::new("/tmp/behind-stalled.mcr"))
        );

        drop(stalled);
        server.shutdown();
    }

    /// Connection-flood bound: silent connections each park a handler
    /// thread for up to `TOTAL_IO_TIMEOUT`, so the accept loop must
    /// cap how many it serves at once. Connections past
    /// `MAX_CONCURRENT_CLIENTS` are closed before the greeting
    /// instead of spawning another handler, and once the flood
    /// drains a legitimate forward goes through again.
    #[test]
    fn connection_flood_is_capped_and_recovers() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            let _ = tx.send(req);
        })
        .unwrap();

        // Fill every handler slot with a silent connection. Reading
        // the greeting proves each handler thread is actually running
        // (and holding its slot) before the excess connections arrive.
        let mut flood = Vec::new();
        for _ in 0..MAX_CONCURRENT_CLIENTS {
            let mut conn = TcpStream::connect(server.addr()).unwrap();
            conn.set_read_timeout(Some(StdDuration::from_secs(5)))
                .unwrap();
            let mut greeting = vec![0u8; INSTANCE_GREETING.len()];
            conn.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, INSTANCE_GREETING);
            flood.push(conn);
        }

        // Excess connections must be rejected promptly: closed with
        // no greeting, not parked in a fresh handler thread.
        for _ in 0..8 {
            let mut excess = TcpStream::connect(server.addr()).unwrap();
            excess
                .set_read_timeout(Some(StdDuration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 64];
            let n = excess.read(&mut buf).unwrap();
            assert_eq!(n, 0, "excess connection was greeted instead of rejected");
        }

        // The flood itself dispatched nothing.
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        // Once the flood drains, slots free up and a legitimate
        // forward succeeds (retrying briefly while handler threads
        // observe EOF and release their slots).
        drop(flood);
        let req = ShowMeRequest {
            path: Some(PathBuf::from("/tmp/after-flood.mcr")),
            ..ShowMeRequest::default()
        };
        let deadline = std::time::Instant::now() + StdDuration::from_secs(5);
        loop {
            match send_request(server.addr(), &req) {
                Ok(()) => break,
                Err(e) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "forward still failing after flood drained: {e}"
                    );
                    std::thread::sleep(StdDuration::from_millis(50));
                }
            }
        }
        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(got.path.as_deref(), Some(Path::new("/tmp/after-flood.mcr")));
        server.shutdown();
    }

    /// w9 file-assoc F1: a bare TCP connect+close to the instance port
    /// must NOT pulse the window — `ShowMe` only fires on an actual
    /// `WM_SHOWME` message. The empty payload decodes to `Default`, but
    /// `Default::encode()` is `"\n\n"`, so the canonical-payload guard
    /// drops it before dispatch.
    #[test]
    fn connect_and_close_does_not_dispatch() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            tx.send(req).unwrap();
        })
        .unwrap();

        // Probe 1: connect and immediately drop — this implementation-scan shape.
        drop(TcpStream::connect(server.addr()).unwrap());
        // Probe 2: read the greeting like a real client, then close
        // without ever writing a request.
        let mut polite = TcpStream::connect(server.addr()).unwrap();
        polite
            .set_read_timeout(Some(StdDuration::from_secs(5)))
            .unwrap();
        let mut greeting = vec![0u8; INSTANCE_GREETING.len()];
        polite.read_exact(&mut greeting).unwrap();
        drop(polite);

        // Give both handler threads time to run their read loops to EOF.
        std::thread::sleep(StdDuration::from_millis(500));
        assert!(
            matches!(
                rx.try_recv(),
                Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected)
            ),
            "connect+close produced a phantom ShowMe dispatch"
        );
        server.shutdown();
    }

    /// Same guard against non-canonical payloads: bytes that decode to
    /// a request but could not have come from `ShowMeRequest::encode`
    /// (here: a bare path with no flags line / trailing newline) are
    /// dropped rather than dispatched.
    #[test]
    fn noncanonical_payload_does_not_dispatch() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            tx.send(req).unwrap();
        })
        .unwrap();

        let mut client = TcpStream::connect(server.addr()).unwrap();
        client
            .set_read_timeout(Some(StdDuration::from_secs(5)))
            .unwrap();
        let mut greeting = vec![0u8; INSTANCE_GREETING.len()];
        client.read_exact(&mut greeting).unwrap();
        // "x.mcr" with no `\nflags\n` tail — decodes to path=Some but is
        // not a canonical encoding.
        client.write_all(b"x.mcr").unwrap();
        client.shutdown(std::net::Shutdown::Both).unwrap();

        std::thread::sleep(StdDuration::from_millis(500));
        assert!(
            matches!(
                rx.try_recv(),
                Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected)
            ),
            "non-canonical payload was dispatched"
        );
        server.shutdown();
    }

    /// Compatibility guard for the canonical check: `ShowMeRequest::default()`
    /// is a REAL request — the launcher's whole `WM_SHOWME2` equivalent
    /// (`forward_show_me`) and the recorder's no-arg second-instance
    /// relaunch (C# posts `WM_SHOWME` even with `LastOpenFile=""`). Its
    /// encoding `"\n\n"` is canonical, so it MUST still dispatch; only
    /// payloads no encoder could have produced are dropped.
    #[test]
    fn default_request_still_dispatches() {
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |req| {
            tx.send(req).unwrap();
        })
        .unwrap();
        send_request(server.addr(), &ShowMeRequest::default()).unwrap();
        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(got, ShowMeRequest::default());
        server.shutdown();
    }

    /// Startup race: the first instance takes the instance lock BEFORE
    /// it binds its `InstanceServer` (file-association registration and
    /// other startup work sit between the two), so a second launch in
    /// that window already sees `AlreadyRunning` while nothing listens
    /// yet. Forwarding must wait briefly for the server to appear
    /// instead of failing on the first `ConnectionRefused` — the
    /// caller exits 0 either way, so a refused forward silently loses
    /// the `.mcr` the user just double-clicked. Skipped when either
    /// launcher port is already bound (a real instance is running).
    #[test]
    fn forward_waits_for_starting_instance_server() {
        let scoped = instance_addr(InstanceKind::Launcher);
        let legacy = legacy_instance_addr(InstanceKind::Launcher);
        for addr in [scoped, legacy] {
            match TcpListener::bind(addr) {
                Ok(probe) => drop(probe),
                Err(_) => return, // port busy — a real instance owns it
            }
        }
        let (tx, rx) = mpsc::channel();
        let binder = std::thread::spawn(move || {
            // The first instance is still starting: its server only
            // appears well after the second instance tries to forward.
            std::thread::sleep(StdDuration::from_millis(400));
            InstanceServer::bind_at(scoped, move |req| {
                let _ = tx.send(req);
            })
            .unwrap()
        });
        let req = ShowMeRequest {
            path: Some(PathBuf::from("/tmp/startup-race.mcr")),
            ..ShowMeRequest::default()
        };
        forward_to_instance(InstanceKind::Launcher, &req)
            .expect("forward must survive the first instance still starting");
        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(
            got.path.as_deref(),
            Some(Path::new("/tmp/startup-race.mcr"))
        );
        binder.join().unwrap().shutdown();
    }

    /// Guard identity is the lock file's inode, so two spellings of
    /// the same config dir (symlinked HOME, `/.` component) contend
    /// on the same flock. The port scope must agree: if it hashes
    /// the raw spelling, the second instance forwards to a port
    /// nobody listens on and the opened file is silently lost.
    #[cfg(unix)]
    #[test]
    fn port_scope_agrees_across_config_dir_spellings() {
        let dir = temp_dir("scope-spelling");
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(port_scope_for(&real), port_scope_for(&link));
        assert_eq!(port_scope_for(&real), port_scope_for(&real.join(".")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The registry hand-off must carry a path's wide units
    /// verbatim: a Windows name may hold unpaired surrogates, and
    /// a lossy `String` round-trip would replace them with
    /// U+FFFD, pointing the receiving instance at another file.
    #[test]
    fn last_open_file_wide_units_round_trip_unpaired_surrogates() {
        // `C:\bad-<lone high>x<lone low>.mcr`
        let units: Vec<u16> = vec![
            b'C' as u16,
            b':' as u16,
            b'\\' as u16,
            b'b' as u16,
            b'a' as u16,
            b'd' as u16,
            b'-' as u16,
            0xD800,
            b'x' as u16,
            0xDC00,
            b'.' as u16,
            b'm' as u16,
            b'c' as u16,
            b'r' as u16,
        ];
        let bytes = reg_sz_bytes_from_wide_units(units.iter().copied());
        assert_eq!(&bytes[bytes.len() - 2..], &[0, 0], "NUL terminator");
        let back = wide_units_from_reg_sz_bytes(&bytes);
        assert_eq!(back, units);
        assert!(!back.contains(&0xFFFD), "no replacement characters");
    }

    /// Values written by older builds are plain UTF-16 text with
    /// a NUL terminator and must read back unchanged; the empty
    /// startup clear and unterminated/odd-length payloads decode
    /// the same way the previous `String` read treated them.
    #[test]
    fn last_open_file_wide_units_read_legacy_plain_text() {
        let plain: Vec<u16> = r"C:\macros\a.mcr".encode_utf16().collect();
        let bytes = reg_sz_bytes_from_wide_units(plain.iter().copied());
        assert_eq!(wide_units_from_reg_sz_bytes(&bytes), plain);
        // No terminator at all.
        assert_eq!(
            wide_units_from_reg_sz_bytes(&bytes[..bytes.len() - 2]),
            plain
        );
        // Extra terminators and a stray odd trailing byte.
        let mut padded = bytes.clone();
        padded.extend_from_slice(&[0, 0, 0x41]);
        assert_eq!(wide_units_from_reg_sz_bytes(&padded), plain);
        // The startup clear: empty in, empty out.
        assert_eq!(reg_sz_bytes_from_wide_units([]), vec![0, 0]);
        assert!(wide_units_from_reg_sz_bytes(&[0, 0]).is_empty());
        assert!(wide_units_from_reg_sz_bytes(&[]).is_empty());
    }

    /// A forwarded `/sched` must survive the Windows broadcast
    /// fallback, not just the TCP path: when the running instance's
    /// socket never answers (bind failed, foreign service on the
    /// port) the second instance broadcasts and exits 0, so a
    /// broadcast payload carrying only the path silently drops the
    /// scheduler request. The flag rides its own hand-off value,
    /// written on every recorder broadcast (so a stale `1` cannot
    /// replay), consumed by the receiver, and cleared at startup
    /// alongside the path. Wiring is source-checked because the
    /// broadcast half is Windows-only; the value encoding itself
    /// is round-tripped below on every platform.
    #[test]
    fn broadcast_handoff_carries_forwarded_scheduler_flag() {
        let src = include_str!("single_instance.rs");
        // Sender: every recorder broadcast writes the flag.
        let broadcast = src
            .split("pub fn broadcast_showme")
            .nth(1)
            .expect("broadcast_showme exists");
        let broadcast = &broadcast[..broadcast.find("\n    // ---").unwrap_or(broadcast.len())];
        assert!(
            broadcast.contains("stage_broadcast_handoff(")
                && broadcast.contains("request.scheduler"),
            "broadcast fallback must hand off the /sched flag, not only the path"
        );
        // Receiver: the broadcast request carries the consumed flag.
        let make_request = src
            .split("fn make_request")
            .nth(1)
            .expect("make_request exists");
        let make_request =
            &make_request[..make_request.find("\n    }").unwrap_or(make_request.len())];
        assert!(
            make_request.contains("scheduler: take_last_open_scheduler()"),
            "broadcast receiver must surface the forwarded /sched flag"
        );
        // Startup: a stale flag from a dead second instance is
        // cleared with the stale path.
        assert!(
            src.contains("win32::write_last_open_scheduler(false)"),
            "first instance must clear a stale scheduler hand-off at startup"
        );
    }

    /// The scheduler hand-off encoding round-trips through the
    /// `REG_SZ` byte form, and only the exact `"1"` counts.
    #[test]
    fn scheduler_handoff_units_round_trip() {
        for scheduler in [true, false] {
            let bytes = reg_sz_bytes_from_wide_units(scheduler_handoff_units(scheduler));
            let units = wide_units_from_reg_sz_bytes(&bytes);
            assert_eq!(scheduler_from_handoff_units(&units), scheduler);
        }
        assert!(!scheduler_from_handoff_units(&[]));
        assert!(!scheduler_from_handoff_units(&[b'0' as u16]));
        assert!(!scheduler_from_handoff_units(&[b'1' as u16, b'1' as u16]));
    }

    /// Staging the two hand-off values must gate the broadcast:
    /// if either registry write fails (or only one of the pair
    /// lands), posting anyway makes the receiver consume a stale
    /// path and/or a stale `"1"` from an earlier hand-off — the
    /// wrong file loads, or the scheduler opens unasked — while
    /// the second instance still exits 0. The write helpers must
    /// therefore report success, and a failed stage must return
    /// an error before any `PostMessage`. Wiring is source-checked
    /// because the broadcast half is Windows-only; the staging
    /// sequence itself is unit-tested below on every platform.
    #[test]
    fn broadcast_handoff_write_failure_must_not_post_stale_pair() {
        // Exclude this test module so the literals below cannot
        // satisfy their own assertions.
        let src = include_str!("single_instance.rs")
            .split("\nmod tests {")
            .next()
            .expect("source before tests");
        assert!(
            src.contains("fn write_registry_sz(name: &str, units: Vec<u16>) -> bool"),
            "hand-off writes must report failure instead of swallowing it"
        );
        let broadcast = src
            .split("pub fn broadcast_showme")
            .nth(1)
            .expect("broadcast_showme exists");
        let broadcast = &broadcast[..broadcast.find("\n    // ---").unwrap_or(broadcast.len())];
        let staged_at = broadcast
            .find("stage_broadcast_handoff")
            .expect("broadcast must stage both hand-off values through the checked sequence");
        let post_at = broadcast
            .find("PostMessageW")
            .expect("broadcast posts the show-me message");
        assert!(
            staged_at < post_at,
            "hand-off values must be staged before the broadcast is posted"
        );
        assert!(
            broadcast[staged_at..post_at].contains("return Err"),
            "a failed hand-off stage must error out instead of posting a stale pair"
        );
    }

    /// The staging sequence itself, against fake slots seeded
    /// with a stale pair (`old.mcr` + scheduler `"1"`) and
    /// per-operation write failures. A failed stage must report
    /// `false` (the caller then posts nothing) and leave both
    /// slots cleared whenever the clears themselves land, so no
    /// later bare broadcast can resurrect half the hand-off.
    #[test]
    fn stage_broadcast_handoff_never_leaves_a_stale_pair() {
        use std::cell::RefCell;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Op {
            Scheduler(bool),
            File(bool),
        }

        // Runs one stage; `fail` picks the operations whose
        // writes do not land. Returns (staged, ops attempted,
        // final (file slot, scheduler slot)).
        fn run(
            scheduler: bool,
            fail: impl Fn(Op) -> bool,
        ) -> (bool, Vec<Op>, (Option<&'static str>, bool)) {
            let state = RefCell::new((Vec::new(), Some("old.mcr"), true));
            let apply = |op: Op| {
                let mut state = state.borrow_mut();
                state.0.push(op);
                if fail(op) {
                    return false;
                }
                match op {
                    Op::Scheduler(value) => state.2 = value,
                    Op::File(present) => state.1 = present.then_some("new.mcr"),
                }
                true
            };
            let staged = stage_broadcast_handoff(
                scheduler,
                |value| apply(Op::Scheduler(value)),
                |present| apply(Op::File(present)),
            );
            let (ops, file, flag) = state.into_inner();
            (staged, ops, (file, flag))
        }

        // Happy path with /sched: flag invalidated first, path
        // written, requested flag written last.
        let (staged, ops, slots) = run(true, |_| false);
        assert!(staged);
        assert_eq!(
            ops,
            [Op::Scheduler(false), Op::File(true), Op::Scheduler(true)]
        );
        assert_eq!(slots, (Some("new.mcr"), true));

        // Happy path without /sched: the invalidated flag slot
        // is already the final state, no second flag write.
        let (staged, ops, slots) = run(false, |_| false);
        assert!(staged);
        assert_eq!(ops, [Op::Scheduler(false), Op::File(true)]);
        assert_eq!(slots, (Some("new.mcr"), false));

        // Path write fails after the flag was invalidated: no
        // post, and the stale path is cleared rather than left
        // for a later bare broadcast to load.
        let (staged, _, slots) = run(true, |op| op == Op::File(true));
        assert!(!staged);
        assert_eq!(slots, (None, false));

        // Final flag write fails: the new path must not stay
        // staged for a later broadcast to pair with whatever
        // flag then holds.
        let (staged, _, slots) = run(true, |op| op == Op::Scheduler(true));
        assert!(!staged);
        assert_eq!(slots, (None, false));

        // The initial invalidation fails once (transient): the
        // stage aborts before writing the path, and the rollback
        // clears still land.
        let attempts = RefCell::new(0);
        let (staged, ops, slots) = run(true, |op| {
            op == Op::Scheduler(false) && {
                let mut attempts = attempts.borrow_mut();
                *attempts += 1;
                *attempts == 1
            }
        });
        assert!(!staged);
        assert!(!ops.contains(&Op::File(true)), "path written: {ops:?}");
        assert_eq!(slots, (None, false));

        // Every write fails (registry unreachable): the stale
        // pair unavoidably remains, but the stage reports
        // failure so the caller posts nothing over it.
        let (staged, _, slots) = run(true, |_| true);
        assert!(!staged);
        assert_eq!(slots, (Some("old.mcr"), true));
    }

    /// The `held` marker inside the lock directory is only an
    /// anti-`rmdir` nicety; the flock on the directory is the actual
    /// exclusion. A stray directory (sync conflict, manual cleanup)
    /// squatting the marker path must not turn acquisition into an
    /// `Io` failure that sends the caller down the unguarded path,
    /// and a FIFO there must not block the write-open forever.
    #[cfg(unix)]
    #[test]
    fn guard_survives_squatted_held_marker() {
        let dir = temp_dir("held-marker");
        let lock_dir = dir.join("recorder.instance.lock.d");
        std::fs::create_dir_all(lock_dir.join("held")).unwrap();
        let _g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("squatted marker must not defeat the lock");
        match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lock DIRECTORY flock is hardening on top of the file
    /// flock, not the exclusion itself. A stray regular file (or
    /// symlink) squatting `<kind>.instance.lock.d` — sync
    /// conflict, backup restore, manual cleanup — must degrade
    /// to the file flock alone, not fail the acquire as `Io`:
    /// callers treat `Io` as forward-first/unguarded, so two GUI
    /// instances could run, or two headless playbacks could
    /// inject input at once, over auxiliary state.
    #[cfg(unix)]
    #[test]
    fn guard_survives_squatted_lock_directory() {
        // Regular file squatting the recorder lock directory.
        let dir = temp_dir("lock-dir-file");
        std::fs::write(dir.join("recorder.instance.lock.d"), b"stray").unwrap();
        let _g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("squatted lock directory must not defeat the file lock");
        match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        let _ = std::fs::remove_dir_all(&dir);

        // Symlink squatting the playback lock directory: same
        // degrade, and playback exclusion still holds.
        let dir = temp_dir("lock-dir-symlink");
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("playback.instance.lock.d")).unwrap();
        let _p1 = SingleInstanceGuard::try_acquire_playback_in(&dir)
            .expect("squatted playback lock directory must not defeat the file lock");
        match SingleInstanceGuard::try_acquire_playback_in(&dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A FIFO squatting the lock-file path must be rejected
    /// promptly as non-regular, never parked on: with mode
    /// `0400` a non-root owner's read/write open fails and the
    /// read-only fallback's plain blocking `open` waited for a
    /// writer forever, before the non-regular check could run,
    /// so the launch hung instead of degrading to the caller's
    /// `Io` path. (The directory opens beside it —
    /// `heal_preexisting_lock_dir_mode` and the lock-directory
    /// flock open — route through `settings_store::open_directory`
    /// for the same swapped-in-FIFO shape.)
    #[cfg(unix)]
    #[test]
    fn guard_rejects_fifo_squatting_lock_file_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("lock-file-fifo");
        let path = dir.join("recorder.instance.lock");
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o400) }, 0);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        let (tx, rx) = mpsc::channel::<bool>();
        let acquire_dir = dir.clone();
        std::thread::spawn(move || {
            let rejected = matches!(
                SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &acquire_dir),
                Err(AcquireError::Io(_))
            );
            let _ = tx.send(rejected);
        });
        let rejected = rx
            .recv_timeout(StdDuration::from_secs(5))
            .expect("lock acquire blocked on a FIFO squatting the lock file");
        assert!(rejected, "FIFO lock file must degrade as Io");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lock file left read-only (restored backup, an earlier
    /// privileged launch) still flocks fine from a read-only fd on
    /// Unix. Refusing it as `Io` sends every launch down the
    /// forward-first/unguarded path, so two instances can run.
    #[cfg(unix)]
    #[test]
    fn guard_acquires_readonly_lock_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("readonly-lock");
        let path = dir.join("recorder.instance.lock");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("read-only lock file must still exclude");
        match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
        }
        drop(g1);
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lock entries must be owner-only. `flock(LOCK_EX)` works
    /// on a read-only fd, so a world-readable lock file (or lock
    /// directory) in a traversable config dir lets any other local
    /// user open it and hold the flock, and every launch then
    /// reports `AlreadyRunning` with no instance running. Fresh
    /// entries are created owner-only, a wide-open entry left by
    /// an older build is tightened on acquire (owner bits kept, so
    /// a read-only lock file stays read-only), and tightening
    /// never chmods through a symlink squatting the lock path.
    #[cfg(unix)]
    #[test]
    fn guard_lock_entries_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        // Fresh entries: no group/other access at all.
        let dir = temp_dir("lock-owner-only-fresh");
        let g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("fresh lock must acquire");
        assert_eq!(mode(&dir.join("recorder.instance.lock")) & 0o077, 0);
        assert_eq!(mode(&dir.join("recorder.instance.lock.d")) & 0o077, 0);
        assert_eq!(
            mode(&dir.join("recorder.instance.lock.d").join("held")) & 0o077,
            0
        );
        drop(g1);
        let _ = std::fs::remove_dir_all(&dir);

        // Wide-open entries left by an older build are tightened,
        // keeping the owner's bits.
        let dir = temp_dir("lock-owner-only-wide");
        std::fs::create_dir_all(dir.join("recorder.instance.lock.d")).unwrap();
        std::fs::write(dir.join("recorder.instance.lock"), b"").unwrap();
        std::fs::set_permissions(
            dir.join("recorder.instance.lock"),
            std::fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        std::fs::set_permissions(
            dir.join("recorder.instance.lock.d"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("wide-open lock must still acquire");
        assert_eq!(mode(&dir.join("recorder.instance.lock")), 0o600);
        assert_eq!(mode(&dir.join("recorder.instance.lock.d")), 0o700);
        drop(g1);
        let _ = std::fs::remove_dir_all(&dir);

        // A read-only lock file stays read-only for the owner.
        let dir = temp_dir("lock-owner-only-readonly");
        let path = dir.join("recorder.instance.lock");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("read-only lock file must still exclude");
        assert_eq!(mode(&path), 0o400);
        drop(g1);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        // A symlink squatting the lock path is followed for the
        // flock (existing behaviour), but its target's mode is
        // never tightened through the link.
        let dir = temp_dir("lock-owner-only-symlink");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("recorder.instance.lock")).unwrap();
        let g1 = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("symlinked lock file must still acquire");
        assert_eq!(mode(&victim), 0o644);
        drop(g1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Child half of [`fresh_lock_dir_survives_extreme_umask`]:
    /// runs alone in its own process (the parent passes
    /// `--exact`) so it can set a process-wide umask.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_lock_dir_child() {
        let (Ok(dir), Ok(mask)) = (
            std::env::var("OMR_EXTREME_UMASK_LOCK_CHILD_DIR"),
            std::env::var("OMR_EXTREME_UMASK_LOCK_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        let dir = PathBuf::from(dir);
        let _guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("lock must acquire under extreme umask");
        // The directory flock itself must be held, not silently
        // degraded away: deleting the lock file under the live
        // guard must not admit a second instance.
        std::fs::remove_file(dir.join("recorder.instance.lock")).unwrap();
        match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
            Err(AcquireError::AlreadyRunning) => {}
            other => panic!(
                "expected AlreadyRunning from the lock directory flock, got {:?}",
                other.map(|_| ())
            ),
        }
        // The directory-lock creation also recreates a missing
        // ancestor chain (its recursive create always did); the
        // created shared ancestor must be healed too.
        let direct_parent = dir.parent().unwrap().join("direct-shared");
        let _direct =
            SingleInstanceGuard::try_acquire_dir_lock(&direct_parent, "recorder.instance.lock")
                .expect("direct lock directory must acquire under extreme umask")
                .expect("direct lock directory flock must be taken");
    }

    /// `mkdir`'s mode is masked by the process umask, so under
    /// an extreme umask (`0777`, or `0277` stripping owner
    /// write) a fresh lock directory was minted `0000`/`0500`
    /// despite the requested `0700`: opening/flocking it (or
    /// creating the `held` marker inside it) failed and the
    /// acquire silently degraded to the file flock alone on
    /// every launch, losing the delete-and-recreate hardening.
    /// A lock directory this call creates must land exactly
    /// `0700`, like a freshly created config directory.
    #[cfg(unix)]
    #[test]
    fn fresh_lock_dir_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let root = temp_dir("lock-dir-umask");

        for mask in [0o777u32, 0o277] {
            let parent = root.join(format!("mask-{mask:o}"));
            let dir = parent.join("OpenMacroRecorder");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "single_instance::tests::extreme_umask_lock_dir_child",
                    "--nocapture",
                ])
                .env("OMR_EXTREME_UMASK_LOCK_CHILD_DIR", &dir)
                .env("OMR_EXTREME_UMASK_LOCK_CHILD_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "lock acquire under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let lock_dir = dir.join("recorder.instance.lock.d");
            assert_eq!(mode(&lock_dir), 0o700, "lock dir under umask {mask:o}");
            assert!(
                lock_dir.join("held").exists(),
                "held marker missing under umask {mask:o}"
            );
            assert_eq!(
                mode(&parent.join("direct-shared")) & 0o700,
                0o700,
                "created ancestor under umask {mask:o} lacks owner access"
            );
            assert_eq!(
                mode(
                    &parent
                        .join("direct-shared")
                        .join("recorder.instance.lock.d")
                ),
                0o700,
                "direct lock dir under umask {mask:o}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Child half of [`fresh_lock_file_survives_extreme_umask`]:
    /// runs alone in its own process (the parent passes
    /// `--exact`) so it can set a process-wide umask.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_lock_file_child() {
        let (Ok(dir), Ok(mask)) = (
            std::env::var("OMR_EXTREME_UMASK_LOCK_FILE_CHILD_DIR"),
            std::env::var("OMR_EXTREME_UMASK_LOCK_FILE_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        let dir = PathBuf::from(dir);
        // First acquire creates the lock file; dropping and
        // re-acquiring proves the file it left behind can be
        // opened again (a `0000` mint cannot, for a non-root
        // owner, even once the umask is sane again).
        let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("first lock acquire under extreme umask");
        drop(guard);
        let _guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("second lock acquire under extreme umask");
    }

    /// The lock file's requested `0600` creation mode is masked
    /// by the process umask like the lock directory's `0700`:
    /// under an extreme umask (`0777`, or `0277` stripping
    /// owner write) a fresh lock file was minted `0000`/`0400`.
    /// The first acquire still succeeded through the creating
    /// fd, but a `0000` file could never be opened again — the
    /// read/write open and the read-only fallback both fail —
    /// so every later launch reported `Io` and went down the
    /// caller's forward-first/unguarded path (duplicate GUI
    /// instances, overlapping headless playbacks) until the
    /// file was removed by hand. A lock file this call creates
    /// must land exactly `0600`. (Assertions are on mode bits:
    /// as root the re-open succeeds regardless.)
    #[cfg(unix)]
    #[test]
    fn fresh_lock_file_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("lock-file-umask");

        for mask in [0o777u32, 0o277] {
            let dir = root
                .join(format!("mask-{mask:o}"))
                .join("OpenMacroRecorder");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "single_instance::tests::extreme_umask_lock_file_child",
                    "--nocapture",
                ])
                .env("OMR_EXTREME_UMASK_LOCK_FILE_CHILD_DIR", &dir)
                .env(
                    "OMR_EXTREME_UMASK_LOCK_FILE_CHILD_MASK",
                    format!("{mask:o}"),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "lock acquire under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mode = std::fs::symlink_metadata(dir.join("recorder.instance.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "lock file under umask {mask:o}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The extreme-umask heal applies only to a lock directory
    /// this call creates, and the pre-existing heal only to one
    /// stripped of owner read/execute. An existing read-only
    /// lock directory keeps its owner bits (the flock still
    /// works from a read-only fd), and a symlink squatting the
    /// lock directory path never has its target chmod-ed.
    #[cfg(unix)]
    #[test]
    fn existing_lock_dir_and_symlink_target_are_not_healed() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        let dir = temp_dir("lock-dir-existing-readonly");
        let lock_dir = dir.join("recorder.instance.lock.d");
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("existing read-only lock dir must still acquire");
        assert_eq!(mode(&lock_dir), 0o500, "existing lock dir was chmod-ed");
        drop(guard);
        let _ = std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);

        let dir = temp_dir("lock-dir-symlink-target");
        let target = dir.join("elsewhere");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("recorder.instance.lock.d")).unwrap();
        let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("symlinked lock dir must degrade to the file lock");
        assert_eq!(mode(&target), 0o500, "symlink target was chmod-ed");
        drop(guard);
        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lock directory minted `0000` by an extreme umask
    /// before the fresh-creation heal existed (or otherwise
    /// stripped of owner read/execute) must not degrade every
    /// launch to the file flock alone forever: opening it for
    /// the directory flock fails for a non-root owner, and
    /// nothing ever repaired the mode. A pre-existing real
    /// directory owned by the effective user and missing owner
    /// read or execute is healed to exactly `0700`; a healthy
    /// `0700` directory is untouched, and another user's
    /// directory is never chmod-ed. (Assertions are on mode
    /// bits: as root the open/flock succeed regardless.)
    #[cfg(unix)]
    #[test]
    fn preexisting_broken_lock_dir_is_healed() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        for broken in [0o000u32, 0o100, 0o600] {
            let dir = temp_dir(&format!("lock-dir-preexisting-{broken:o}"));
            let lock_dir = dir.join("recorder.instance.lock.d");
            std::fs::create_dir_all(&lock_dir).unwrap();
            std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(broken)).unwrap();
            let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
                .expect("pre-existing broken lock dir must still acquire");
            assert_eq!(
                mode(&lock_dir),
                0o700,
                "pre-existing lock dir mode {broken:o} was not healed"
            );
            assert!(
                lock_dir.join("held").exists(),
                "held marker missing after healing mode {broken:o}"
            );
            // The directory flock itself must be held, not
            // silently degraded away: deleting the lock file
            // under the live guard must not admit a second
            // instance.
            std::fs::remove_file(dir.join("recorder.instance.lock")).unwrap();
            match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
                Err(AcquireError::AlreadyRunning) => {}
                other => panic!(
                    "expected AlreadyRunning from the healed lock directory flock, got {:?}",
                    other.map(|_| ())
                ),
            }
            drop(guard);
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Healthy existing directory: untouched.
        let dir = temp_dir("lock-dir-preexisting-healthy");
        let lock_dir = dir.join("recorder.instance.lock.d");
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
            .expect("healthy lock dir must acquire");
        assert_eq!(mode(&lock_dir), 0o700, "healthy lock dir was chmod-ed");
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);

        // Another user's broken directory is never chmod-ed
        // (only testable as root, where chown is permitted and
        // the flock still succeeds despite the mode).
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            let dir = temp_dir("lock-dir-preexisting-other-owner");
            let lock_dir = dir.join("recorder.instance.lock.d");
            std::fs::create_dir_all(&lock_dir).unwrap();
            std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let c_path = std::ffi::CString::new(lock_dir.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: c_path is a valid NUL-terminated path.
            assert_eq!(unsafe { libc::chown(c_path.as_ptr(), 65534, 65534) }, 0);
            let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
                .expect("other-owned lock dir must degrade, not fail the acquire");
            assert_eq!(
                mode(&lock_dir),
                0o000,
                "another user's lock dir was chmod-ed"
            );
            drop(guard);
            let _ = std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A lock file minted `0000` by an extreme umask before the
    /// fresh-creation heal existed (or otherwise stripped of
    /// owner read) must not report `Io` on every launch forever:
    /// neither the read/write open nor the read-only fallback
    /// can open it for a non-root owner, so every launch went
    /// down the caller's forward-first/unguarded path
    /// (duplicate GUI instances, overlapping headless
    /// playbacks) until the file was removed by hand — the
    /// lock directory's healed failure one entry over. A
    /// pre-existing real file owned by the effective user and
    /// missing owner read regains exactly that bit (a
    /// read-only lock file still flocks, and the tightening
    /// then strips group/other as usual); a symlink's target
    /// and another user's file are never chmod-ed.
    /// (Assertions are on mode bits: as root the opens succeed
    /// regardless.)
    #[cfg(unix)]
    #[test]
    fn preexisting_broken_lock_file_is_healed() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        for (broken, healed) in [(0o000u32, 0o400u32), (0o200, 0o600), (0o100, 0o500)] {
            let dir = temp_dir(&format!("lock-file-preexisting-{broken:o}"));
            let path = dir.join("recorder.instance.lock");
            std::fs::write(&path, b"").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(broken)).unwrap();
            let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
                .expect("pre-existing broken lock file must still acquire");
            assert_eq!(
                mode(&path),
                healed,
                "pre-existing lock file mode {broken:o} was not healed"
            );
            match SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir) {
                Err(AcquireError::AlreadyRunning) => {}
                other => panic!("expected AlreadyRunning, got {:?}", other.map(|_| ())),
            }
            drop(guard);
            // The healed file can be opened again on later launches.
            let _guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
                .expect("healed lock file must re-acquire");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // A symlink squatting the lock path never has its
        // target chmod-ed, even a broken one.
        let dir = temp_dir("lock-file-preexisting-symlink");
        let target = dir.join("elsewhere");
        std::fs::write(&target, b"keep").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("recorder.instance.lock")).unwrap();
        let _ = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir);
        assert_eq!(mode(&target), 0o000, "symlink target was chmod-ed");
        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);

        // Another user's broken file is never chmod-ed (only
        // testable as root, where chown is permitted and the
        // flock still succeeds despite the mode).
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            let dir = temp_dir("lock-file-preexisting-other-owner");
            let path = dir.join("recorder.instance.lock");
            std::fs::write(&path, b"").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: c_path is a valid NUL-terminated path.
            assert_eq!(unsafe { libc::chown(c_path.as_ptr(), 65534, 65534) }, 0);
            let guard = SingleInstanceGuard::try_acquire_in(InstanceKind::Recorder, &dir)
                .expect("other-owned lock file must still acquire as root");
            assert_eq!(mode(&path), 0o000, "another user's lock file was chmod-ed");
            drop(guard);
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Two config dirs differing only in non-UTF-8 bytes are
    /// different lock contexts; a lossy `display()` scope maps both
    /// to the same replacement-char string and thus the same port,
    /// so one context's second instance forwards into the other's
    /// server (and the other's server fails to bind).
    #[cfg(unix)]
    #[test]
    fn port_scope_distinguishes_non_utf8_config_dirs() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("scope-nonutf8");
        let a = dir.join(std::ffi::OsString::from_vec(b"cfg-\xff".to_vec()));
        let b = dir.join(std::ffi::OsString::from_vec(b"cfg-\xfe".to_vec()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_ne!(port_scope_for(&a), port_scope_for(&b));
        // The same dir still scopes to itself.
        assert_eq!(port_scope_for(&a), port_scope_for(&a));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Forwarding must not wait out the full greeting deadline on a
    /// silent foreign service squatting a candidate port: each
    /// attempt gets a short greeting budget, errors as `TimedOut`,
    /// and still writes no request bytes.
    #[test]
    fn forward_greeting_budget_bounds_silent_peer() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let received = read_all_peer(&mut stream);
            tx.send(received).unwrap();
        });
        let start = std::time::Instant::now();
        let err = send_request_with_greeting_timeout(
            addr,
            &ShowMeRequest::default(),
            StdDuration::from_millis(300),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < StdDuration::from_secs(2),
            "silent peer held the attempt for {:?}",
            start.elapsed()
        );
        let received = rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
        assert!(received.is_empty(), "client wrote {received:?}");
        server.join().unwrap();
    }

    /// A macro file literally named like the v2 magic header: the
    /// legacy layout would put the magic on the first line, where
    /// the decoder reads it as a v2 frame and drops the request as
    /// malformed instead of opening the file.
    #[test]
    fn magic_named_path_roundtrips_and_dispatches() {
        let req = ShowMeRequest {
            path: Some(PathBuf::from("openrecorder-instance-v2")),
            autoplay: true,
            ..ShowMeRequest::default()
        };
        assert_eq!(ShowMeRequest::decode(&req.encode()), req);
        let (tx, rx) = mpsc::channel();
        let server = InstanceServer::bind_at(SocketAddr::from(([127, 0, 0, 1], 0)), move |r| {
            tx.send(r).unwrap();
        })
        .unwrap();
        send_request(server.addr(), &req).unwrap();
        let got = rx.recv_timeout(StdDuration::from_secs(2)).unwrap();
        assert_eq!(got, req);
        server.shutdown();
    }
}
