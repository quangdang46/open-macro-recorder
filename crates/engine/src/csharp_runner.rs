//! `RUN CSHARP` execution via a `dotnet` subprocess (internal notes A1).
//!
//! The C# specified compiles the `CSharpCode` payload in-memory (CodeDom /
//! Roslyn) and invokes `Program.Main`. There is no Roslyn equivalent in
//! Rust, so when a .NET SDK is present this module shells out to it:
//! a throwaway SDK-style project is built in a temp dir and the produced
//! DLL is run from this process's working directory (so the script's
//! relative file paths resolve like the in-process `Main` and every
//! other file command, not inside the throwaway project), with stdin
//! inherited and stdout/stderr piped through
//! tee drains (live to our own stdout/stderr, bounded tail kept) so
//! `Console` output behaves like the in-process specified on a
//! terminal and is not silently lost in the GUI, which has no
//! console. Compile errors are
//! parsed back into the specified `"Line N: msg"` shape and surfaced
//! through the same `ShowMessage` channel the specified behaviour uses for compile
//! failures.
//!
//! When no usable `dotnet` is found the caller falls back to the honest
//! parse-but-error behaviour (A1 option 3): the playback host is told
//! execution is not supported in this build. Nothing here changes the
//! file format — `.mcr` content still round-trips byte-for-byte.
//!
//! Target framework selection: `dotnet --list-runtimes` and
//! `dotnet --list-sdks` are probed. The newest installed runtime wins,
//! capped at the newest SDK version — an SDK cannot build a target
//! newer than itself (`NETSDK1045`), and a runtime-only install
//! cannot build at all, which is reported as a missing SDK rather
//! than as a compile error in the user's code. When the cap puts
//! the target below every installed runtime of that framework, the
//! run enables `DOTNET_ROLL_FORWARD=LatestMajor` so the newer
//! runtime executes it. If a `Microsoft.WindowsDesktop.App`
//! runtime is present the project targets `net<M>.0-windows` with
//! `UseWindowsForms` so the stock template (`MessageBox.Show`) and user
//! the desktop UI code compile; otherwise it targets plain `net<M>.0` and
//! the desktop UI references fail to compile with a clear `Line N` error
//! instead of silently doing something else.
//!
//! The probe and build are bounded (30 seconds / 5 minutes — a stuck
//! SDK or NuGet restore must not hang playback forever) and every phase
//! polls the playback stop flag, killing the child when playback stops,
//! mirroring the specified synchronous `Main` invocation on the
//! playback thread.
//!
//! The build is hermetic against folder-based build customisation:
//! MSBuild and the `dotnet` host search the project folder *and every
//! parent* for `Directory.Build.props` / `.targets` / `.rsp`,
//! `Directory.Packages.props`, `.editorconfig`, and `global.json`, and
//! the throwaway project lives under the shared temp directory — so a
//! file in a parent folder (another local user's, in a shared `/tmp`;
//! or the user's own, above a redirected temp dir) could change how
//! the script compiles, redirect its output, pin a different SDK, or
//! run build logic of its own. Empty stop-search files in the project
//! folder, the import-disabling MSBuild properties, `-noautoresponse`,
//! and a `global.json` pinning the probed SDK close those searches.
//! NuGet restore searches the same way for `nuget.config`, so the
//! project also carries its own config clearing inherited package
//! sources, fallback folders, audit sources (restore's
//! vulnerability audit contacts those even when package sources
//! are cleared) and package source mapping (which names sources
//! the clear removed), re-enabling automatic restore a parent
//! config may have disabled, with the package/http caches
//! redirected into the throwaway folder: a parent folder's config
//! must not redirect restore to another source (network traffic, a
//! substituted reference pack, a poisoned shared cache) or break it
//! by clearing sources itself. The project declares no package
//! references — script code has no way to add one — but restore
//! can still need a source: the selected target may be older than
//! the SDK (a newer SDK beside only an older WindowsDesktop
//! runtime targets that runtime), and the SDK bundles reference
//! and host packs only for its own version, so stock `dotnet
//! build` downloads the older targeting packs during restore.
//! Clearing every source made that machine fail NU1101 on every
//! script. The config therefore re-adds exactly one source — the
//! stock nuget.org feed — mapped to just the known framework
//! reference/host pack ids, so a parent-configured source still
//! cannot substitute a pack, and restore contacts the network
//! only when a targeting pack is actually missing.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Env var overriding the `dotnet` executable used for `RUN CSHARP`
/// (tests point it at a stub; users with an SDK off `PATH` can point it
/// at the real binary). Defaults to `"dotnet"`.
pub const DOTNET_ENV_VAR: &str = "OPENRECORDER_DOTNET";

/// Upper bound for the `dotnet build` phase. A restore that cannot finish
/// (offline first run, broken SDK) must not wedge playback forever; the
/// run phase has no wall-clock bound — like the specified synchronous
/// `Main` call, a user script may run as long as it likes, and playback
/// stop still kills it.
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);

/// Upper bound for the `dotnet --list-runtimes` probe. Normally
/// sub-second; a broken/hung SDK must not wedge playback (and the
/// probe polls the stop flag like the other phases).
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Poll interval while waiting on a `dotnet` child.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Outcome of one `RUN CSHARP` execution attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum RunCSharpOutcome {
    /// The script ran and `Main` returned 0.
    Executed,
    /// The build failed; the message is already in the specified
    /// `"Line N: msg"` shape (or a plain line when unparseable).
    CompileError(String),
    /// No usable `dotnet` executable/runtime was found.
    DotnetMissing,
    /// Playback was stopped while the child was running; the child was
    /// killed.
    Stopped,
    /// The script ran but `Main` exited non-zero (or was killed by a
    /// signal, reported as `-1`). The string is the tail of the
    /// script's stderr (the unhandled-exception report, when there
    /// is one; the stdout tail when stderr is empty) — in the GUI
    /// there is no console, so inherited stdio alone would leave
    /// the user with a bare exit code.
    NonZeroExit(i32, String),
    /// An infrastructure failure (temp dir, spawning, …) with a
    /// human-readable message for the `ShowMessage` channel.
    Error(String),
}

/// The `dotnet` executable to spawn for every phase, resolved to
/// an absolute path whenever it can be found.
///
/// A GUI launched from the desktop does not inherit the shell
/// `PATH` (notably on macOS, where the SDK installer puts
/// `dotnet` in `/usr/local/share/dotnet` and only shell profiles
/// learn about it), so a bare `"dotnet"` reported a missing SDK on
/// machines where one is installed in the standard location. When
/// `PATH` has no usable `dotnet`, the standard install locations
/// are tried before giving up. Resolving once to an absolute path
/// also pins the same executable across phases: the build child
/// runs with the throwaway project as its working directory, so a
/// relative override or a relative `PATH` entry would otherwise be
/// reinterpreted against that directory and fail (or find
/// something else) after the probe succeeded.
fn dotnet_exe() -> String {
    let override_var = std::env::var(DOTNET_ENV_VAR).ok();
    let path_var = std::env::var_os("PATH");
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_dotnet_exe(
        override_var.as_deref(),
        path_var.as_deref(),
        &dotnet_candidates(),
        &cwd,
        &is_executable_file,
    )
}

/// Pure resolution behind [`dotnet_exe`]; `is_executable` is
/// injected so the search order is unit-testable without touching
/// the real filesystem layout.
fn resolve_dotnet_exe(
    override_var: Option<&str>,
    path_var: Option<&std::ffi::OsStr>,
    candidates: &[PathBuf],
    cwd: &Path,
    is_executable: &dyn Fn(&Path) -> bool,
) -> String {
    // An empty/whitespace override is a configuration slip, not a
    // request to spawn nothing: treat it as unset.
    if let Some(over) = override_var.map(str::trim).filter(|s| !s.is_empty()) {
        if over.contains('/') || (cfg!(windows) && over.contains('\\')) {
            // Explicit path: honour it exactly (a missing one
            // reports `DotnetMissing` rather than silently using
            // a different SDK), made absolute against the
            // recorder's working directory — the phases that
            // change directory must not reinterpret it.
            let path = Path::new(over);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            return absolute.to_string_lossy().into_owned();
        }
        // Bare name: resolve it on `PATH` like the default, but
        // never fall back to the standard locations — the user
        // asked for that specific executable.
        return search_path(over, path_var, cwd, is_executable).unwrap_or_else(|| over.to_string());
    }
    if let Some(found) = search_path("dotnet", path_var, cwd, is_executable) {
        return found;
    }
    for candidate in candidates {
        if is_executable(candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "dotnet".to_string()
}

/// Upper bound on unique `PATH` directories probed by one
/// `dotnet` lookup, mirroring the OPEN FILE program search
/// (`bounded_path_dirs` in the headless backend, Linux-only
/// there; this lookup runs on every platform, so the bound is
/// kept local). Real values hold a handful of entries (a few
/// dozen with every toolchain manager installed); 256 is
/// generous headroom.
const PATH_SEARCH_MAX_DIRS: usize = 256;

/// Upper bound on total `PATH` entries scanned (duplicates
/// included) by one `dotnet` lookup, so a duplicate flood
/// cannot stall the scan itself. Mirrors the OPEN FILE bound.
const PATH_SEARCH_MAX_ENTRIES: usize = 4096;

/// Find `name` on `PATH`, returning an absolute path. Relative
/// (and empty, i.e. current-directory) entries are pinned against
/// `cwd` — the recorder's working directory at resolution time —
/// instead of being reinterpreted by each phase child. Entries
/// that name a directory or a non-executable file are skipped
/// rather than stopping the search with a spawn error.
///
/// Every directory probed is stat'ed synchronously on the
/// playback thread, once per `RUN CSHARP`, so the search is
/// bounded like the OPEN FILE one ([`PATH_SEARCH_MAX_DIRS`]
/// unique dirs probed, [`PATH_SEARCH_MAX_ENTRIES`] entries
/// scanned): a huge `PATH` must not stall playback probing dir
/// after dir. Entries past the caps are dropped (the
/// executable simply is not found there, the same verdict as
/// it being absent — never a different executable, and the
/// standard-location fallback still applies); duplicate
/// entries — real `PATH` values repeat dirs — never change a
/// first-match verdict, so they are dropped without consuming
/// the unique budget. Relative and empty entries keep their
/// `PATH` meaning and order, exactly as the shell resolves
/// them; only exact duplicates are dropped.
fn search_path(
    name: &str,
    path_var: Option<&std::ffi::OsStr>,
    cwd: &Path,
    is_executable: &dyn Fn(&Path) -> bool,
) -> Option<String> {
    #[cfg(windows)]
    let file_name = if name.contains('.') {
        name.to_string()
    } else {
        format!("{name}.exe")
    };
    #[cfg(not(windows))]
    let file_name = name.to_string();
    let path_var = path_var?;
    let mut seen: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(path_var).take(PATH_SEARCH_MAX_ENTRIES) {
        if seen.len() >= PATH_SEARCH_MAX_DIRS {
            break;
        }
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir.clone());
        let base = if dir.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else if dir.is_absolute() {
            dir
        } else {
            cwd.join(dir)
        };
        let candidate = base.join(&file_name);
        if is_executable(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Standard `dotnet` install locations, tried when `PATH` has no
/// usable executable (see [`dotnet_exe`]). `DOTNET_ROOT` — the
/// variable the install script tells users to set alongside the
/// `PATH` entry a GUI launch loses — wins over the fixed paths.
fn dotnet_candidates() -> Vec<PathBuf> {
    let exe_name = if cfg!(windows) {
        "dotnet.exe"
    } else {
        "dotnet"
    };
    let mut candidates = Vec::new();
    if let Some(candidate) = env_rooted_candidate(std::env::var_os("DOTNET_ROOT"), &[exe_name]) {
        candidates.push(candidate);
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/usr/local/share/dotnet/dotnet"));
        candidates.push(PathBuf::from("/opt/homebrew/opt/dotnet/libexec/dotnet"));
        candidates.push(PathBuf::from("/usr/local/opt/dotnet/libexec/dotnet"));
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/share/dotnet/dotnet"));
        candidates.push(PathBuf::from("/usr/lib/dotnet/dotnet"));
        candidates.push(PathBuf::from("/usr/local/share/dotnet/dotnet"));
    }
    #[cfg(windows)]
    {
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(candidate) =
                env_rooted_candidate(std::env::var_os(var), &["dotnet", exe_name])
            {
                candidates.push(candidate);
            }
        }
    }
    // The install-script location (`~/.dotnet`).
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    if let Some(candidate) =
        env_rooted_candidate(std::env::var_os(home_var), &[".dotnet", exe_name])
    {
        candidates.push(candidate);
    }
    candidates
}

/// A `dotnet` candidate rooted at an environment-provided base
/// directory (`DOTNET_ROOT`, `ProgramFiles`, `HOME`/
/// `USERPROFILE`), or `None` when the value is unset, empty or
/// relative. A relative base would name an executable under
/// whatever directory the probe happens to run from — and the
/// resolved candidate is handed to the build child, whose working
/// directory is the throwaway project, so it could execute a
/// namesake planted there instead of the installed
/// SDK (the same rule the base-dir lookups apply to `HOME`).
fn env_rooted_candidate(root: Option<std::ffi::OsString>, parts: &[&str]) -> Option<PathBuf> {
    let mut candidate = root.map(PathBuf::from).filter(|p| p.is_absolute())?;
    for part in parts {
        candidate.push(part);
    }
    Some(candidate)
}

/// The `dotnet` child currently running (probe/build/run) and the
/// throwaway project dir it owns, if any. Registered so the
/// interrupt path (`interrupt` module) can kill the child and
/// remove the temp dir when the process is SIGINT/SIGTERM'd or the
/// console is closed — without it the user's script kept running
/// as an orphan and the temp project leaked. One slot is enough:
/// playback runs one `RUN CSHARP` at a time.
struct ActiveChild {
    pid: u32,
    temp_dir: Option<PathBuf>,
    own_process_group: bool,
    /// Descendant tracker for this child (Linux/macOS; see
    /// [`DescendantTracker`]), shared so interrupt cleanup can
    /// kill recorded `setsid` descendants too, not just the
    /// process group / ppid tree.
    tracker: Option<std::sync::Arc<TrackerShared>>,
}

static ACTIVE_CHILD: std::sync::Mutex<Option<ActiveChild>> = std::sync::Mutex::new(None);

fn register_active_child(
    pid: u32,
    temp_dir: Option<PathBuf>,
    own_process_group: bool,
    tracker: Option<std::sync::Arc<TrackerShared>>,
) {
    *ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveChild {
        pid,
        temp_dir,
        own_process_group,
        tracker,
    });
}

fn clear_active_child(pid: u32) {
    let mut slot = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().map(|active| active.pid) == Some(pid) {
        *slot = None;
    }
}

/// Interrupt cleanup: kill the running `dotnet` child (hard kill —
/// a script ignoring SIGTERM must not outlive the recorder) and
/// remove its temp project. Called from the `interrupt` module on
/// the way out; also harmless when nothing is running.
pub(crate) fn interrupt_cleanup() {
    let active = ACTIVE_CHILD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let Some(active) = active else {
        return;
    };
    let ActiveChild {
        pid,
        temp_dir,
        own_process_group,
        tracker,
    } = active;
    if let Some(tracker) = &tracker {
        // Final sweep while the child is still alive: on Linux
        // an instantly daemonised `setsid` grandchild is adopted
        // by the supervisor (see `arm_linux_supervisor`), so it
        // is visible here even if no poll sweep ever ran; once
        // the child is dead it reparents to init and the chain
        // is lost.
        tracker.scan_now();
    }
    kill_tree(pid, own_process_group);
    if let Some(tracker) = tracker {
        // Stop the poller first so its final scan is merged
        // before the recorded set is read, then kill the
        // recorded descendants that escaped the group/ppid nets
        // via `setsid`. Bounded wait: interrupt cleanup runs
        // under a watchdog and must not hang on the poller.
        tracker.request_stop();
        tracker.wait_stopped(Duration::from_secs(1));
        // One more sweep: children forked by a recorded
        // descendant during the tree kill are still reachable
        // through that descendant as a seed.
        tracker.scan_now();
        tracker.kill_recorded();
    }
    if let Some(dir) = temp_dir {
        if temp_tree_within_budget(
            &dir,
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            TEMP_CLEANUP_SYNC_MAX_DEPTH,
        ) {
            // The just-killed child may still hold files open for
            // a moment (Windows DLL locks); retry briefly, then
            // give up — the process is exiting either way, so no
            // background retry here (see `TempDirGuard` for the
            // normal path). Each attempt is a bounded sweep, so a
            // tree that grows between the budget walk and removal
            // still cannot stretch one attempt without limit.
            remove_dir_all_with_retry(
                &dir,
                10,
                Duration::from_millis(50),
                Duration::from_millis(50),
                TEMP_CLEANUP_SYNC_MAX_ENTRIES,
                &mut |path| remove_temp_tree_bounded_result(path),
                &mut std::thread::sleep,
            );
        } else {
            // Over budget: a script that filled its throwaway
            // project with a huge or very deep tree must not make
            // interrupt cleanup delete all of it inline — that
            // would eat the whole cleanup grace and the watchdog
            // would force-exit mid-delete anyway. One bounded
            // pass, then leave the rest rather than hang exit.
            remove_temp_tree_bounded(&dir, TEMP_CLEANUP_SYNC_MAX_ENTRIES);
        }
    }
}

/// Largest throwaway-project tree (entries, root included) that
/// cleanup deletes synchronously on the playback/interrupt path.
/// A normal build output plus package cache is well under this;
/// a script that leaves more behind gets the detached sweep
/// (`TempDirGuard`) or a single bounded pass (interrupt) instead
/// of blocking playback stop / process exit on an O(tree) delete.
const TEMP_CLEANUP_SYNC_MAX_ENTRIES: usize = 4096;
/// Deepest throwaway-project tree deleted synchronously; deeper
/// trees go to the detached `remove_dir_all`, whose relative
/// opens are not limited by path length the way the bounded
/// sweep's absolute paths are.
const TEMP_CLEANUP_SYNC_MAX_DEPTH: usize = 64;
/// Entry cap for the read-only clear on the detached sweep,
/// where walking a large package cache is fine but an unbounded
/// walk of a script-filled tree is not.
const TEMP_CLEANUP_DETACHED_CLEAR_MAX_ENTRIES: usize = 262_144;

/// Whether `dir`'s tree fits the synchronous-cleanup budget:
/// at most `max_entries` entries (root included) and
/// `max_depth` levels below the root. The walk itself is
/// bounded by the same budget — it stops as soon as either is
/// exceeded — and never follows symlinks (a link counts as one
/// leaf, however large its target) or opens anything (FIFOs and
/// devices a script leaves behind are leaves too). A missing
/// root, a root symlink, or a non-directory root fits: removing
/// it is a single unlink. An unreadable directory does not fit:
/// its size is unknown, so it belongs on the detached path.
fn temp_tree_within_budget(dir: &Path, max_entries: usize, max_depth: usize) -> bool {
    let root = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if root.file_type().is_symlink() || !root.is_dir() {
        return true;
    }
    let mut seen = 1usize;
    if seen > max_entries {
        return false;
    }
    // Pending directories to scan, with their depth below root.
    // Total pushes are bounded by `seen`, so this stack is too.
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    while let Some((path, depth)) = stack.pop() {
        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(_) => return false,
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            seen += 1;
            if seen > max_entries {
                return false;
            }
            // `file_type` does not follow symlinks.
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    if depth + 1 > max_depth {
                        return false;
                    }
                    stack.push((entry.path(), depth + 1));
                }
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }
    true
}

/// Remove the throwaway project at `path` in one unbounded
/// sweep (detached thread only): a root symlink or non-directory
/// is unlinked itself, never deleted through — the script runs
/// with the project as its working directory and can replace
/// the project dir with a link to somewhere else. Interior
/// symlinks are likewise unlinked, not followed, by
/// `remove_dir_all`.
fn remove_temp_dir_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => std::fs::remove_file(path),
        Ok(_) => std::fs::remove_dir_all(path),
        Err(e) => Err(e),
    }
}

/// [`remove_temp_tree_bounded`] at the synchronous budget, as a
/// `Result` for `remove_dir_all_with_retry`'s injected remover.
fn remove_temp_tree_bounded_result(path: &Path) -> std::io::Result<()> {
    if remove_temp_tree_bounded(path, TEMP_CLEANUP_SYNC_MAX_ENTRIES) {
        Ok(())
    } else {
        Err(std::io::Error::other("temp tree not fully removed"))
    }
}

/// Delete `dir`'s tree visiting at most `max_entries` entries
/// (root included); returns whether the root is gone. Iterative
/// post-order, so depth cannot overflow the call stack, and the
/// pending stack is bounded by the visit budget. Symlinks are
/// unlinked, never followed; FIFOs/devices are unlinked, never
/// opened. Entries that cannot be deleted (locked, read-only,
/// path too long) are left and reported as not-gone so the
/// caller's retry / read-only clear can run. A root symlink or
/// non-directory is a single unlink.
fn remove_temp_tree_bounded(dir: &Path, max_entries: usize) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            let _ = std::fs::remove_file(dir);
            return dir.symlink_metadata().is_err();
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    // Entries are counted as they are queued, not as they are
    // visited: a single very wide directory must not queue a
    // million paths before the budget is ever checked.
    let mut seen = 1usize;
    if seen > max_entries {
        return false;
    }
    let mut complete = true;
    let mut budget_spent = false;
    // (path, children already queued). A directory is removed on
    // its second visit, after its children.
    let mut stack: Vec<(PathBuf, bool)> = vec![(dir.to_path_buf(), false)];
    while let Some((path, expanded)) = stack.pop() {
        if expanded {
            if std::fs::remove_dir(&path).is_err() && path.symlink_metadata().is_ok() {
                complete = false;
            }
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            if std::fs::remove_file(&path).is_err() && path.symlink_metadata().is_ok() {
                complete = false;
            }
            continue;
        }
        if budget_spent {
            // Already queued entries still get deleted below,
            // but no new directory is opened: the walk stays
            // within budget however wide/deep the tree is.
            complete = false;
            continue;
        }
        match std::fs::read_dir(&path) {
            Ok(entries) => {
                stack.push((path, true));
                for entry in entries {
                    seen += 1;
                    if seen > max_entries {
                        budget_spent = true;
                        complete = false;
                        break;
                    }
                    match entry {
                        Ok(entry) => stack.push((entry.path(), false)),
                        Err(_) => complete = false,
                    }
                }
            }
            Err(_) => complete = false,
        }
    }
    complete && dir.symlink_metadata().is_err()
}

/// Remove `dir`, retrying a bounded number of times with
/// exponential backoff (`initial_delay`, doubling up to
/// `max_delay`) between attempts. A single attempt lost the race
/// against a just-killed `dotnet` child still releasing file locks
/// (Windows DLLs, an antivirus scan, a daemonised grandchild
/// finishing its last write), leaving the throwaway project —
/// script source included — behind in the temp directory. Returns
/// whether the directory is gone. `remove`/`sleep` are injected so
/// the retry schedule is unit-testable without a real file lock.
fn remove_dir_all_with_retry(
    dir: &Path,
    attempts: u32,
    initial_delay: Duration,
    max_delay: Duration,
    clear_readonly_max_entries: usize,
    remove: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    sleep: &mut dyn FnMut(Duration),
) -> bool {
    // Gone means nothing sits at the path — a dangling symlink
    // left where the project was is not gone (`exists` follows
    // the link and would call it removed).
    let gone = |dir: &Path| dir.symlink_metadata().is_err();
    let mut delay = initial_delay;
    let mut cleared_readonly = false;
    for attempt in 0..attempts.max(1) {
        if remove(dir).is_ok() || gone(dir) {
            return true;
        }
        if attempt + 1 < attempts {
            if !cleared_readonly {
                // The package cache lives inside the throwaway
                // project and extracted package files are
                // read-only; on Windows deleting a read-only file
                // fails outright, so retrying alone never removes
                // the project. Clear the flag through the tree
                // once — later failures are the lock race above,
                // and re-walking a package cache per attempt would
                // only slow the bounded retry down. The walk is
                // entry-budgeted like the removal it serves.
                cleared_readonly = true;
                clear_readonly_recursive(dir, clear_readonly_max_entries);
            }
            sleep(delay);
            delay = (delay * 2).min(max_delay);
        }
    }
    gone(dir)
}

/// Best-effort clear of the read-only flag on `dir` and everything
/// under it, so removal can delete read-only files (see
/// `remove_dir_all_with_retry`). Symlinks are not followed: a
/// script can leave a link to a file outside the throwaway
/// project, and cleanup must not chmod a file it does not own —
/// removing the link itself needs no permission change.
fn clear_readonly_recursive(dir: &Path, max_entries: usize) {
    // Entries are processed as each directory is scanned and
    // only subdirectories are queued, so memory stays with the
    // pending-directory count rather than the whole tree; the
    // visit budget bounds both. Best-effort: entries past the
    // budget keep their flag and removal may leave them.
    let mut seen = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        seen += 1;
        if seen > max_entries {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&path, perms);
        }
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries.flatten() {
                    seen += 1;
                    if seen > max_entries {
                        return;
                    }
                    let entry_path = entry.path();
                    let Ok(entry_meta) = std::fs::symlink_metadata(&entry_path) else {
                        continue;
                    };
                    if entry_meta.file_type().is_symlink() {
                        continue;
                    }
                    if entry_meta.is_dir() {
                        stack.push(entry_path);
                    } else {
                        let mut perms = entry_meta.permissions();
                        if perms.readonly() {
                            perms.set_readonly(false);
                            let _ = std::fs::set_permissions(&entry_path, perms);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    // SAFETY: kill(2) on a pid we spawned and registered.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: OpenProcess/TerminateProcess on a pid we spawned;
    // failure (already exited) is ignored.
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(handle, 1);
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn kill_pid(_pid: u32) {}

/// Kill `pid` and every descendant it spawned. Killing only the
/// direct `dotnet` child orphaned whatever the script itself had
/// started (`Process.Start`, a shell helper, MSBuild workers): the
/// macro was told to stop, but the grandchild kept running with no
/// owner. Two nets, because each alone has a hole:
///
/// - Process group (`own_process_group`, Unix): the child was
///   spawned as leader of its own group, so `kill(-pid)` reaches
///   every member — including a grandchild that double-forked and
///   was orphaned, whose ppid chain may no longer lead back
///   to `pid` at all (a daemonised helper holding the stdout pipe
///   or the temp project open survived stop/timeout that way). It
///   also reaches anything forked in the scan-to-kill window below.
///   Only a descendant that calls `setsid` itself (and is then
///   orphaned) escapes it — on Linux and macOS the
///   [`DescendantTracker`] recorded it (pid + process start
///   time; on Linux the child's subreaper adoption keeps it in
///   the ppid tree even if it daemonised before the first sweep)
///   and the stop/timeout/interrupt paths kill it from that
///   record; on
///   Windows the kill-on-close job (no breakaway permitted)
///   already covers it.
/// - ppid enumeration: descendants are collected BEFORE any kill —
///   killing an intermediate first reparents its children to init
///   and the ppid chain that identifies them is lost — then killed
///   deepest-first, the root last. This is the only net on Windows
///   (where the kill-on-close job is the backstop) and for the
///   run phase on a terminal: there the script must stay in the
///   terminal foreground group or `Console.ReadLine` under
///   `--play` dies with SIGTTIN, so it shares our group and a
///   group kill would hit the recorder itself. Probe/build have
///   no stdin and always get their own group; the run phase gets
///   one whenever stdin is not a terminal (GUI, headless).
///   On Linux this enumeration also reaches an instantly
///   daemonised `setsid` grandchild: the phase child is a child
///   supervisor is a child subreaper (see
///   `arm_linux_supervisor`), so the orphan reparents to the
///   supervisor, not to init, and stays in its ppid tree
///   until the recorder decides kill vs release.
fn kill_tree(pid: u32, own_process_group: bool) {
    let mut descendants = descendant_pids(pid);
    if own_process_group {
        kill_process_group(pid);
    }
    descendants.reverse();
    for descendant in descendants {
        kill_pid(descendant);
    }
    kill_pid(pid);
}

/// SIGKILL the process group led by `pid`. The `getpgrp` guard is
/// load-bearing: if `pid` ever numerically equals our own group id
/// (pid reuse), `kill(-pid)` would kill the recorder's group.
#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // SAFETY: kill(2)/getpgrp on a group we created for our child.
    unsafe {
        if pid as libc::pid_t != libc::getpgrp() {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

/// All descendants of `root` (excluding `root` itself), breadth-first
/// so [`kill_tree`] can reverse it into deepest-first order. Pure
/// over `(pid, ppid)` pairs so the walk is unit-testable everywhere;
/// the platform scans below only supply the pairs.
fn descendants_from_pairs(root: u32, pairs: &[(u32, u32)]) -> Vec<u32> {
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid) in pairs {
            if ppid == parent && pid != root && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

#[cfg(target_os = "linux")]
fn descendant_pids(root: u32) -> Vec<u32> {
    let pairs: Vec<(u32, u32)> = proc_snapshot()
        .into_iter()
        .map(|(pid, ppid, _starttime)| (pid, ppid))
        .collect();
    descendants_from_pairs(root, &pairs)
}

/// One `/proc` sweep: `(pid, ppid, starttime)` for every process
/// visible to us. Entries that vanish mid-scan are skipped.
#[cfg(target_os = "linux")]
fn proc_snapshot() -> Vec<(u32, u32, u64)> {
    let mut snapshot = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) {
                if let Some((ppid, starttime)) = parse_stat_ppid_starttime(&stat) {
                    snapshot.push((pid, ppid, starttime));
                }
            }
        }
    }
    snapshot
}

/// The starttime of one process, or `None` if it is gone (or
/// `/proc` is unavailable).
#[cfg(target_os = "linux")]
fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_ppid_starttime(&stat).map(|(_, starttime)| starttime)
}

/// Pack a macOS process start time (`pbi_start_tvsec` /
/// `pbi_start_tvusec`, wall-clock) into the single `u64` pin the
/// tracker records, in microseconds. `None` for a value that
/// cannot be a real start time (microseconds out of range, or
/// overflow) — no pin, no record, so a malformed reading can
/// never alias a different incarnation. Microsecond resolution
/// is the pin's strength: a reused pid would have to start in
/// the same microsecond as the recorded process to alias it,
/// and pid reuse itself requires the pid space to wrap first.
#[cfg(any(target_os = "macos", test))]
fn pack_macos_start_time(sec: u64, usec: u64) -> Option<u64> {
    if usec >= 1_000_000 {
        return None;
    }
    sec.checked_mul(1_000_000)?.checked_add(usec)
}

/// Validate one `proc_bsdinfo` reading into a snapshot entry
/// `(pid, ppid, starttime)`: the record must name the pid that
/// was asked about (a mismatch means the table changed under
/// us — drop it rather than record against the wrong process)
/// and carry a packable start time. Pure over the raw fields
/// so the validation is unit-testable off macOS.
#[cfg(any(target_os = "macos", test))]
fn bsdinfo_snapshot_entry(
    requested_pid: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    start_sec: u64,
    start_usec: u64,
) -> Option<(u32, u32, u64)> {
    if requested_pid == 0 || pbi_pid != requested_pid {
        return None;
    }
    Some((
        requested_pid,
        pbi_ppid,
        pack_macos_start_time(start_sec, start_usec)?,
    ))
}

/// One process's `(pid, ppid, starttime)` via libproc
/// `proc_pidinfo(PROC_PIDTBSDINFO)`, or `None` if it is gone,
/// not ours to inspect (other users' processes are refused —
/// descendants of our child are ours, so tracking is
/// unaffected), or the reading does not validate. The struct
/// layout comes from `libc`, and the byte count must match it
/// exactly before any field is read.
#[cfg(target_os = "macos")]
fn macos_proc_entry(pid: u32) -> Option<(u32, u32, u64)> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    // SAFETY: proc_bsdinfo is plain C data (integers and char
    // arrays), so an all-zero value is valid; proc_pidinfo
    // either fills it completely (returning its size) or the
    // reading is discarded below without touching the fields.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    // SAFETY: buffer is exactly `size` bytes, as passed.
    let returned = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size as libc::c_int,
        )
    };
    if returned != size as libc::c_int {
        return None;
    }
    bsdinfo_snapshot_entry(
        pid,
        info.pbi_pid,
        info.pbi_ppid,
        info.pbi_start_tvsec,
        info.pbi_start_tvusec,
    )
}

/// One libproc sweep: `(pid, ppid, starttime)` for every
/// process visible to us. Entries that vanish or refuse
/// inspection mid-scan are skipped. `proc_listallpids`
/// returns a count of pids (not bytes — the buffer size
/// argument is the byte count); a buffer that comes back
/// exactly full may have been truncated, so it is doubled
/// and retried, bounded, rather than silently tracking a
/// partial table.
#[cfg(target_os = "macos")]
fn proc_snapshot() -> Vec<(u32, u32, u64)> {
    let mut capacity = 1024usize;
    let pids = loop {
        let mut buf = vec![0 as libc::pid_t; capacity];
        let bytes = match i32::try_from(capacity * std::mem::size_of::<libc::pid_t>()) {
            Ok(bytes) => bytes,
            Err(_) => return Vec::new(),
        };
        // SAFETY: buf holds `capacity` pid_t values and `bytes`
        // is its size in bytes, as the API expects.
        let written =
            unsafe { libc::proc_listallpids(buf.as_mut_ptr() as *mut libc::c_void, bytes) };
        if written <= 0 {
            return Vec::new();
        }
        let written = written as usize;
        if written < capacity {
            buf.truncate(written);
            break buf;
        }
        if capacity >= 1 << 20 {
            // Implausibly large table: track what fit rather
            // than grow without bound.
            break buf;
        }
        capacity *= 2;
    };
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| macos_proc_entry(pid as u32))
        .collect()
}

/// The starttime of one process, or `None` if it is gone (or
/// not ours to inspect).
#[cfg(target_os = "macos")]
fn proc_starttime(pid: u32) -> Option<u64> {
    macos_proc_entry(pid).map(|(_, _, starttime)| starttime)
}

/// The ppid field of a `/proc/<pid>/stat` line (see below).
/// Test-only: production sweeps use the starttime-pinning parse.
#[cfg(test)]
fn parse_stat_ppid(stat: &str) -> Option<u32> {
    parse_stat_ppid_starttime(stat).map(|(ppid, _)| ppid)
}

/// The `(ppid, starttime)` fields of a `/proc/<pid>/stat` line:
/// `pid (comm) state ppid ... starttime ...` — comm may contain
/// spaces and parens, so fields are parsed after the LAST `)`.
/// After comm, state is field 3 and starttime (clock ticks since
/// boot, unique per process incarnation) is field 22, i.e.
/// index 19 of the post-comm fields.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_ppid_starttime(stat: &str) -> Option<(u32, u64)> {
    let after_comm = stat.rsplit_once(')')?.1;
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    // Skip fields 5..=21 (indices 2..=18) to reach starttime.
    let starttime: u64 = fields.nth(17)?.parse().ok()?;
    Some((ppid, starttime))
}

/// Most `(pid, ppid)` pairs the macOS kill-time `ps` scan
/// retains — the same table-size bound the libproc snapshot
/// above applies. A real table is orders of magnitude
/// smaller; the cap only bites a table swollen by the very
/// script being stopped (or a misbehaving `ps`), whose output
/// must not grow retention without bound on the stop path.
/// Pairs past the cap are drained and dropped, so a
/// descendant listed only there falls back to the
/// process-group and tracker nets, as with the snapshot cap.
#[cfg(any(target_os = "macos", test))]
const PS_PAIRS_MAX_RETAINED: usize = 1 << 20;

/// Wall-clock bound on the whole macOS kill-time `ps` scan —
/// reading its stdout to EOF *and* waiting for it to exit.
/// `ps` normally answers in milliseconds; the bound only bites
/// a hung or trickling `ps` (or a table so swollen the drain
/// itself runs long), which previously blocked playback stop
/// indefinitely on this path. On expiry the child is killed
/// and the scan degrades to the empty result a failed scan
/// returns, leaving the process-group and tracker nets to
/// cover the tree.
#[cfg(target_os = "macos")]
const PS_SCAN_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest `ps -axo pid=,ppid=` line retained for parsing.
/// Two padded decimal pids need well under this; a longer
/// line is malformed and dropped whole — never parsed
/// truncated, which could name a wrong pid to kill.
#[cfg(any(target_os = "macos", test))]
const PS_LINE_MAX_RETAINED_BYTES: usize = 64;

#[cfg(target_os = "macos")]
fn descendant_pids(root: u32) -> Vec<u32> {
    // Kill-time ppid enumeration stays on `ps`: it covers every
    // user, while the libproc snapshot the tracker sweeps with
    // (above) only returns processes we may inspect. That is
    // enough for tracking — descendants of our own child are
    // ours — but the one-shot kill net keeps the wider view.
    // A failed scan degrades to the old direct-child kill.
    // Stdout is stream-parsed with bounded retention (see
    // [`read_ps_pairs`]) instead of `Command::output()`, which
    // retained all of stdout and stderr plus a decoded copy;
    // stderr is not read at all, so it goes to null rather
    // than a pipe nobody drains.
    let spawned = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(child) = spawned else {
        return Vec::new();
    };
    collect_ps_descendants(child, root, PS_SCAN_TIMEOUT)
}

/// Collect descendants from a spawned `ps`-shaped child within
/// `timeout` of wall clock, covering both draining stdout to
/// EOF and waiting for exit. Every failure verdict matches the
/// unbounded scan this replaced: a non-zero exit (or a wait
/// error) discards whatever was printed, and a read error
/// keeps the pairs parsed so far for the status check. Only
/// the timeout is new: on expiry the child is killed (and
/// reaped under a short second bound) and the result is the
/// empty degrade, so a hung `ps` can no longer hold playback
/// stop hostage.
#[cfg(all(any(target_os = "macos", test), unix))]
fn collect_ps_descendants(mut child: Child, root: u32, timeout: Duration) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    let pairs = match child.stdout.take() {
        Some(stdout) => match read_ps_pairs_bounded(stdout, PS_PAIRS_MAX_RETAINED, deadline) {
            Some(pairs) => pairs,
            None => {
                kill_and_reap_bounded(&mut child);
                return Vec::new();
            }
        },
        None => Vec::new(),
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return descendants_from_pairs(root, &pairs);
            }
            Ok(Some(_)) | Err(_) => return Vec::new(),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_and_reap_bounded(&mut child);
                    return Vec::new();
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
            }
        }
    }
}

/// Kill `child` and reap it under a short bound. SIGKILL
/// normally reaps at once; the bound keeps even an
/// uninterruptible child from reintroducing the hang this
/// path exists to remove — past it the `Child` is dropped
/// unreaped (a zombie at worst, until this process exits)
/// rather than waited on.
#[cfg(all(any(target_os = "macos", test), unix))]
fn kill_and_reap_bounded(child: &mut Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
            }
        }
    }
}

/// Parse one `ps -axo pid=,ppid=` line into a `(pid, ppid)`
/// pair; malformed lines yield `None`.
#[cfg(any(target_os = "macos", test))]
fn parse_ps_line(line: &[u8]) -> Option<(u32, u32)> {
    let mut fields = std::str::from_utf8(line).ok()?.split_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    Some((pid, ppid))
}

/// Parse `ps -axo pid=,ppid=` text into `(pid, ppid)` pairs;
/// malformed lines are skipped. Test-only: production
/// stream-parses via [`read_ps_pairs`].
#[cfg(test)]
fn parse_ps_pairs(text: &str) -> Vec<(u32, u32)> {
    text.lines()
        .filter_map(|line| parse_ps_line(line.as_bytes()))
        .collect()
}

/// Stream-parse `ps -axo pid=,ppid=` output, retaining at
/// most `max_pairs` pairs. Reading continues to EOF past
/// the cap (and past any over-long line, dropped whole) so
/// `ps` never blocks on a full pipe, but neither the pair
/// list nor the current line grows without bound. A read
/// error ends the scan with whatever parsed so far; the
/// caller still checks the exit status before trusting it.
#[cfg(any(target_os = "macos", test))]
fn read_ps_pairs(reader: &mut impl std::io::Read, max_pairs: usize) -> Vec<(u32, u32)> {
    let mut parser = PsPairParser::new(max_pairs);
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => parser.feed(&chunk[..n]),
        }
    }
    parser.finish()
}

/// [`read_ps_pairs`] under a wall-clock `deadline`: `poll(2)`
/// gates every read, so a `ps` that holds stdout open without
/// writing (or trickles forever) cannot block the caller past
/// the deadline. Returns `None` only on deadline expiry; EOF
/// and read errors end the scan with the pairs parsed so far,
/// exactly as the unbounded reader does, for the caller's
/// exit-status check.
#[cfg(all(any(target_os = "macos", test), unix))]
fn read_ps_pairs_bounded(
    mut stdout: std::process::ChildStdout,
    max_pairs: usize,
    deadline: Instant,
) -> Option<Vec<(u32, u32)>> {
    use std::io::Read as _;
    use std::os::unix::io::AsRawFd as _;

    let mut parser = PsPairParser::new(max_pairs);
    let mut chunk = [0u8; 8192];
    loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        // Round up so a sub-millisecond remainder still polls
        // briefly instead of busy-spinning on a 0 timeout.
        let wait_ms = ((deadline - now).as_nanos().div_ceil(1_000_000) as i32).max(1);
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd over the child's stdout pipe,
        // owned by `stdout` for the whole call.
        let ready = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if ready == 0 {
            continue; // Deadline re-checked at the loop top.
        }
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        // Readable, hung up, or errored: the read itself
        // reports which (data, EOF, or error) without blocking
        // — this thread is the pipe's only reader.
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => parser.feed(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    Some(parser.finish())
}

/// Incremental `ps -axo pid=,ppid=` stream parser shared by
/// the blocking and deadline-bounded readers: at most
/// `max_pairs` pairs retained, an over-long line dropped
/// whole, draining never stops early.
#[cfg(any(target_os = "macos", test))]
struct PsPairParser {
    pairs: Vec<(u32, u32)>,
    line: Vec<u8>,
    line_overlong: bool,
    max_pairs: usize,
}

#[cfg(any(target_os = "macos", test))]
impl PsPairParser {
    fn new(max_pairs: usize) -> Self {
        Self {
            pairs: Vec::new(),
            line: Vec::new(),
            line_overlong: false,
            max_pairs,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.finish_line();
            } else if self.line.len() < PS_LINE_MAX_RETAINED_BYTES {
                self.line.push(byte);
            } else {
                self.line_overlong = true;
            }
        }
    }

    fn finish_line(&mut self) {
        if !self.line_overlong && self.pairs.len() < self.max_pairs {
            if let Some(pair) = parse_ps_line(&self.line) {
                self.pairs.push(pair);
            }
        }
        self.line.clear();
        self.line_overlong = false;
    }

    fn finish(mut self) -> Vec<(u32, u32)> {
        if !self.line.is_empty() || self.line_overlong {
            self.finish_line();
        }
        self.pairs
    }
}

#[cfg(windows)]
fn descendant_pids(root: u32) -> Vec<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut pairs = Vec::new();
    // SAFETY: snapshot handle is closed on all paths; a failed
    // snapshot degrades to the old direct-child kill.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return Vec::new();
        };
        if snap.is_invalid() {
            return Vec::new();
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                pairs.push((entry.th32ProcessID, entry.th32ParentProcessID));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    descendants_from_pairs(root, &pairs)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn descendant_pids(_root: u32) -> Vec<u32> {
    Vec::new()
}

/// How often the descendant tracker sweeps the process table
/// while a `dotnet` phase child is alive (Linux: one small
/// `/proc` `stat` read per visible process; macOS: one
/// libproc query per visible process). This bounds the cost
/// to one sweep per interval on one thread, only while a
/// phase is running; 50 ms is dense enough to record a
/// descendant whose intermediate parent lives even briefly
/// (the usual daemonise-then-exit shape) without scanning
/// continuously.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const DESCENDANT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Sweep interval for the first [`DESCENDANT_EARLY_POLL_WINDOW`]
/// of a phase. A short-lived phase child can spawn a daemon,
/// orphan it, and exit inside one steady-state 50 ms interval,
/// before any sweep records the daemon; on Linux the orphan is
/// adopted by the supervisor (see `arm_linux_supervisor`),
/// which holds it past the phase exit, and on macOS
/// there is no adoption at all. Sweeping densely at phase
/// start — on top of the synchronous sweep `DescendantTracker`
/// runs at spawn — narrows that window to a few milliseconds.
/// The cost is bounded: at most ~50 extra sweeps on one thread
/// per phase. macOS sweeps cost more per process (one libproc
/// query each), so its early interval is wider.
#[cfg(target_os = "linux")]
const DESCENDANT_EARLY_POLL_INTERVAL: Duration = Duration::from_millis(5);
#[cfg(target_os = "macos")]
const DESCENDANT_EARLY_POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(all(test, not(any(target_os = "linux", target_os = "macos"))))]
const DESCENDANT_EARLY_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// How long the dense early sweeping lasts. Long enough to
/// cover a phase child that daemonises and exits immediately;
/// after it, a daemon spawned mid-phase is still recorded by
/// the steady-state sweeps (and, on Linux, kept visible by
/// subreaper adoption until the child dies), so dense sweeping
/// for the whole phase would buy little for its cost.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const DESCENDANT_EARLY_POLL_WINDOW: Duration = Duration::from_millis(250);

/// Sweep interval `elapsed` after the tracker started: dense
/// early, steady-state after. Pure so the schedule is
/// unit-testable everywhere.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn descendant_poll_interval(elapsed: Duration) -> Duration {
    if elapsed < DESCENDANT_EARLY_POLL_WINDOW {
        DESCENDANT_EARLY_POLL_INTERVAL
    } else {
        DESCENDANT_POLL_INTERVAL
    }
}

/// Cap on recorded descendants per phase, so a script spawning
/// processes in a loop cannot grow the record without bound.
/// At the cap, entries no longer present in the sweep are pruned
/// first (they are dead and cannot need killing); only if the
/// record is still full of live processes are new ones skipped.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const MAX_TRACKED_DESCENDANTS: usize = 8192;

/// Recorded descendants: pid -> (starttime, discovery sequence).
/// The starttime pins the process incarnation (a reused pid has
/// a different one and is never killed or used as a seed); the
/// sequence lets the kill run newest-first, so children are
/// killed before the parents that could respawn them.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
#[derive(Default)]
struct RecordedDescendants {
    map: std::collections::HashMap<u32, (u64, u64)>,
    next_seq: u64,
}

/// Shared state of one phase child's descendant tracker. On
/// Linux and macOS a poller thread records every descendant
/// of the child (pid + starttime) while it runs; on
/// stop/timeout/interrupt the recorded pids whose starttime
/// still matches are killed, which reaches a descendant that
/// called `setsid` and was
/// orphaned — invisible to both the process-group kill (new
/// session) and ppid enumeration at kill time (reparented to
/// init). On normal completion the record is discarded and
/// nothing is killed: a helper the script deliberately left
/// running stays running, exactly as before.
///
/// Residuals, honestly: on Linux a supervisor process (see
/// `arm_linux_supervisor`) holds the child-subreaper flag for
/// the phase, so a descendant that daemonises, calls `setsid`,
/// and loses its intermediate parent is adopted by the
/// supervisor — including when the phase child itself exits
/// inside the same sweep interval. The supervisor then stays
/// alive past the phase exit, reporting it over a control
/// socket, until [`wait_child`] decides: a stop/timeout
/// pending at that decision kills the adopted daemon from the
/// tracker record / ppid enumeration (the daemon is still the
/// supervisor's child, so the final sweep cannot miss it),
/// while a genuinely normal completion releases the
/// supervisor and the detached helper reparents to init and
/// survives. A stop pressed after that release decision is a
/// stop for the next command, exactly as a stop pressed after
/// a normally observed exit was before. The supervisor gives
/// up waiting for the decision after a bounded fallback
/// (recorder wedged) and exits mirroring the phase status,
/// and an external kill of the supervisor itself (or of the
/// recorder, `SIGKILL` included — `PR_SET_PDEATHSIG` then
/// terminates the supervisor and the phase child, but an
/// adopted `setsid` grandchild reparents to init and
/// survives) still escapes, as does a kernel too old for
/// `PR_SET_CHILD_SUBREAPER` or a failed control socketpair,
/// which degrade to the previous polling-only tracking. On
/// macOS there is no subreaper, so the
/// daemonise-and-orphan-inside-one-sweep-interval window
/// remains there at the dense-sweep width; the sweep also
/// only sees processes we may inspect, so a descendant that
/// changes owner (setuid helper) drops out of the record's
/// view, though the `ps` ppid net and the process group still
/// apply at kill time. The macOS sweep is compile-checked
/// and its pure logic unit-tested, but not yet exercised on a
/// real Mac, and macOS has no PDEATHSIG equivalent at all.
/// Elsewhere this is a no-op: Windows is covered by the
/// kill-on-close job.
struct TrackerShared {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    root: u32,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    root_starttime: Option<u64>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    recorded: std::sync::Mutex<RecordedDescendants>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stop: (std::sync::Mutex<bool>, std::sync::Condvar),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stopped: (std::sync::Mutex<bool>, std::sync::Condvar),
    /// Recorder end of the Linux supervisor control socket
    /// (see `arm_linux_supervisor`); owned here so interrupt
    /// cleanup and `wait_child` share it, closed on drop.
    #[cfg(target_os = "linux")]
    control_fd: Option<i32>,
    #[cfg(target_os = "linux")]
    control_state: std::sync::Mutex<ControlState>,
}

/// Parsed supervisor control messages (Linux): a hello naming
/// the supervisor/phase pids, then — only when adopted
/// children are still live at phase exit — the phase-exit
/// report the supervisor then waits on a decision for.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct ControlState {
    buf: Vec<u8>,
    phase_exited: bool,
    eof: bool,
}

impl TrackerShared {
    fn new(root: u32, control_fd: Option<i32>) -> std::sync::Arc<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            #[cfg(not(target_os = "linux"))]
            let _ = control_fd;
            std::sync::Arc::new(TrackerShared {
                root,
                // Pin the child's incarnation: after it is
                // reaped its pid could be reused, and a sweep
                // must never adopt the reuser's children.
                root_starttime: proc_starttime(root),
                recorded: std::sync::Mutex::new(RecordedDescendants::default()),
                stop: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
                stopped: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
                #[cfg(target_os = "linux")]
                control_fd,
                #[cfg(target_os = "linux")]
                control_state: std::sync::Mutex::new(ControlState::default()),
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (root, control_fd);
            std::sync::Arc::new(TrackerShared {})
        }
    }

    fn request_stop(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let (lock, wake) = &self.stop;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            wake.notify_all();
        }
    }

    /// Wait (bounded) for the poller thread to exit, so its
    /// final sweep is merged before [`Self::kill_recorded`]
    /// reads the record. Used by interrupt cleanup, which does
    /// not own the thread handle.
    fn wait_stopped(&self, timeout: Duration) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let (lock, wake) = &self.stopped;
            let deadline = Instant::now() + timeout;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*stopped {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (guard, _) = wake
                    .wait_timeout(stopped, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                stopped = guard;
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = timeout;
        }
    }

    /// Kill every recorded descendant whose pid still belongs
    /// to the recorded incarnation. The starttime is re-read
    /// immediately before each kill, so a pid reused after the
    /// descendant died is left alone; the recorder itself, the
    /// phase child (already tree-killed), and pid 1 are never
    /// targets even if a sweep somehow recorded them.
    fn kill_recorded(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut entries: Vec<(u32, u64, u64)> = {
                let recorded = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
                recorded
                    .map
                    .iter()
                    .map(|(&pid, &(starttime, seq))| (pid, starttime, seq))
                    .collect()
            };
            entries.sort_by_key(|&(_, _, seq)| std::cmp::Reverse(seq));
            let self_pid = std::process::id();
            for (pid, starttime, _) in entries {
                if pid <= 1 || pid == self_pid || pid == self.root {
                    continue;
                }
                if proc_starttime(pid) == Some(starttime) {
                    kill_pid(pid);
                }
            }
        }
    }

    /// Run one sweep now (no-op where there is no tracker).
    /// The stop/timeout/interrupt paths call this while the
    /// phase child is still alive, before any kill, so an
    /// adopted orphan is recorded even if stop landed before
    /// the first poll sweep.
    fn scan_now(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.scan_and_record();
    }

    /// Linux supervisor: drain the control socket
    /// (non-blocking) and report whether the phase-exit
    /// message has arrived — the phase child is dead, adopted
    /// children are still live, and the supervisor is holding
    /// them until [`Self::release_supervisor`] or a kill.
    /// `false` everywhere else / without a supervisor.
    fn poll_phase_exit(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Some(fd) = self.control_fd else {
                return false;
            };
            let mut state = self.control_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.phase_exited || state.eof {
                return state.phase_exited;
            }
            let mut chunk = [0u8; 64];
            loop {
                // SAFETY: read on the control socket we own.
                let n =
                    unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
                if n > 0 {
                    state.buf.extend_from_slice(&chunk[..n as usize]);
                    while state.buf.len() >= SUPERVISOR_MSG_LEN {
                        let msg: Vec<u8> = state.buf.drain(..SUPERVISOR_MSG_LEN).collect();
                        if let Some((_, _, status)) = parse_supervisor_msg(&msg) {
                            if status != SUPERVISOR_HELLO_STATUS {
                                state.phase_exited = true;
                            }
                        }
                    }
                    if state.phase_exited {
                        return true;
                    }
                } else if n == 0 {
                    state.eof = true;
                    return state.phase_exited;
                } else {
                    return state.phase_exited;
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Linux supervisor: release it after a normal-completion
    /// decision. It exits mirroring the phase status and its
    /// adopted children reparent to init, unharmed. No-op
    /// elsewhere / without a supervisor; a failed write means
    /// it is already gone, which try_wait observes.
    fn release_supervisor(&self) {
        #[cfg(target_os = "linux")]
        if let Some(fd) = self.control_fd {
            // SAFETY: write on the control socket we own.
            unsafe {
                libc::write(fd, b"R".as_ptr() as *const libc::c_void, 1);
            }
        }
    }

    /// One process-table sweep: record every current
    /// descendant of the phase child — and of every
    /// already-recorded descendant still matching its
    /// starttime, so children forked by a `setsid` grandchild
    /// after it was orphaned are recorded too. Seeds are
    /// starttime-verified against this sweep, so a reused pid
    /// never adopts an unrelated subtree into the record.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn scan_and_record(&self) {
        let snapshot = proc_snapshot();
        let present: std::collections::HashSet<u32> =
            snapshot.iter().map(|&(pid, _, _)| pid).collect();
        let found = {
            let recorded = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
            descendants_to_record(
                self.root,
                self.root_starttime,
                &recorded.map,
                &snapshot,
                std::process::id(),
            )
        };
        if found.is_empty() {
            return;
        }
        let mut recorded = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
        merge_recorded(&mut recorded, found, &present);
    }
}

#[cfg(target_os = "linux")]
impl Drop for TrackerShared {
    fn drop(&mut self) {
        if let Some(fd) = self.control_fd.take() {
            // SAFETY: closing the control socket we own; the
            // supervisor sees EOF and exits if it was still
            // holding adopted children.
            unsafe {
                libc::close(fd);
            }
        }
    }
}

/// Pure sweep logic: which `(pid, starttime)` pairs one
/// snapshot proves are descendants of the phase child (or of
/// an already-recorded descendant), breadth-first so parents
/// precede children. The root and every recorded seed must
/// still match their recorded starttime in this snapshot —
/// a reused pid is never a seed, so its (unrelated) children
/// are never adopted. The recorder itself is never recorded
/// or traversed through: its other children are not the
/// script's.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn descendants_to_record(
    root: u32,
    root_starttime: Option<u64>,
    recorded: &std::collections::HashMap<u32, (u64, u64)>,
    snapshot: &[(u32, u32, u64)],
    self_pid: u32,
) -> Vec<(u32, u64)> {
    let by_pid: std::collections::HashMap<u32, (u32, u64)> = snapshot
        .iter()
        .map(|&(pid, ppid, starttime)| (pid, (ppid, starttime)))
        .collect();
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for &(pid, ppid, _) in snapshot {
        children.entry(ppid).or_default().push(pid);
    }
    let mut frontier: Vec<u32> = Vec::new();
    if root_starttime.is_some()
        && by_pid.get(&root).map(|&(_, starttime)| starttime) == root_starttime
    {
        frontier.push(root);
    }
    for (&pid, &(starttime, _)) in recorded {
        if by_pid.get(&pid).map(|&(_, current)| current) == Some(starttime) {
            frontier.push(pid);
        }
    }
    let mut visited: std::collections::HashSet<u32> = frontier.iter().copied().collect();
    let mut found: Vec<(u32, u64)> = Vec::new();
    // Breadth-first (index-walked queue) so parents are
    // recorded before their children.
    let mut head = 0;
    while head < frontier.len() {
        let parent = frontier[head];
        head += 1;
        if let Some(kids) = children.get(&parent) {
            for &pid in kids {
                if !visited.insert(pid) {
                    continue;
                }
                if pid == self_pid {
                    continue;
                }
                if pid > 1 && pid != root {
                    if let Some(&(_, starttime)) = by_pid.get(&pid) {
                        found.push((pid, starttime));
                    }
                }
                frontier.push(pid);
            }
        }
    }
    found
}

/// Pure record update: merge one sweep's finds into the
/// record. A pid already recorded with the same starttime
/// keeps its discovery sequence; the same pid with a new
/// starttime is a new incarnation that is genuinely a
/// descendant again, so it is re-pinned. At the cap, entries
/// absent from this sweep (`present`) are pruned first; only
/// if the record is still full of live processes are new
/// finds skipped.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn merge_recorded(
    recorded: &mut RecordedDescendants,
    found: Vec<(u32, u64)>,
    present: &std::collections::HashSet<u32>,
) {
    for (pid, starttime) in found {
        match recorded.map.get(&pid) {
            Some(&(known, _)) if known == starttime => {}
            Some(_) => {
                let seq = recorded.next_seq;
                recorded.next_seq += 1;
                recorded.map.insert(pid, (starttime, seq));
            }
            None => {
                if recorded.map.len() >= MAX_TRACKED_DESCENDANTS {
                    recorded.map.retain(|pid, _| present.contains(pid));
                    if recorded.map.len() >= MAX_TRACKED_DESCENDANTS {
                        continue;
                    }
                }
                let seq = recorded.next_seq;
                recorded.next_seq += 1;
                recorded.map.insert(pid, (starttime, seq));
            }
        }
    }
}

/// Owner of one phase child's descendant poller thread
/// (Linux/macOS; a no-op shell elsewhere). Started by [`spawn_dotnet`] for
/// every phase — probe, build, and run, including the run
/// phase on a terminal where there is no process group to
/// kill — and stopped by [`wait_child`] on every outcome, so
/// the thread never outlives the child it tracks. Dropping it
/// also stops and joins the thread (without killing anything).
struct DescendantTracker {
    shared: std::sync::Arc<TrackerShared>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DescendantTracker {
    fn start(root: u32, control_fd: Option<i32>) -> Self {
        let shared = TrackerShared::new(root, control_fd);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            // Initial sweep synchronously, before the caller
            // starts waiting: narrows the window in which a
            // fast daemonise + `setsid` + orphan can complete
            // unseen to the spawn-to-here gap.
            shared.scan_and_record();
            let thread_shared = std::sync::Arc::clone(&shared);
            let handle = std::thread::spawn(move || {
                // Mark stopped even on panic, so interrupt
                // cleanup's bounded wait can proceed.
                struct StoppedGuard(std::sync::Arc<TrackerShared>);
                impl Drop for StoppedGuard {
                    fn drop(&mut self) {
                        let (lock, wake) = &self.0.stopped;
                        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        wake.notify_all();
                    }
                }
                let _guard = StoppedGuard(std::sync::Arc::clone(&thread_shared));
                let started = Instant::now();
                loop {
                    let (lock, wake) = &thread_shared.stop;
                    let deadline = Instant::now() + descendant_poll_interval(started.elapsed());
                    let mut stop = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*stop {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let (guard, _) = wake
                            .wait_timeout(stop, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        stop = guard;
                    }
                    if *stop {
                        break;
                    }
                    drop(stop);
                    thread_shared.scan_and_record();
                }
            });
            DescendantTracker {
                shared,
                handle: Some(handle),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            DescendantTracker { shared }
        }
    }

    fn shared(&self) -> std::sync::Arc<TrackerShared> {
        std::sync::Arc::clone(&self.shared)
    }

    /// Final sweep before a stop/timeout kill, while the phase
    /// child is still alive (see [`TrackerShared::scan_now`]).
    fn scan_now(&self) {
        self.shared.scan_now();
    }

    fn poll_phase_exit(&self) -> bool {
        self.shared.poll_phase_exit()
    }

    fn release_supervisor(&self) {
        self.shared.release_supervisor();
    }

    /// Stop the poller and join it, discarding the record
    /// (normal completion: nothing recorded is killed).
    fn finish(&mut self) {
        self.shared.request_stop();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Stop the poller (joining it, so the final sweep is
    /// merged) and kill the recorded descendants that still
    /// match their starttime. Stop/timeout only.
    fn stop_and_kill_recorded(&mut self) {
        self.finish();
        // Children forked by a recorded descendant during the
        // tree kill are still reachable through it as a seed.
        self.shared.scan_now();
        self.shared.kill_recorded();
    }
}

impl Drop for DescendantTracker {
    fn drop(&mut self) {
        self.finish();
    }
}

/// `PR_SET_CHILD_SUBREAPER` (Linux ≥ 3.4); `libc` does not
/// expose the constant on Linux/glibc.
#[cfg(target_os = "linux")]
const PR_SET_CHILD_SUBREAPER: libc::c_int = 36;

/// Supervisor control message: `[magic, supervisor_pid,
/// phase_pid, status]` as native-endian `i32`s. The hello
/// (sent right after the supervisor forks the phase child)
/// carries [`SUPERVISOR_HELLO_STATUS`]; the phase-exit report
/// carries the phase child's raw wait status.
#[cfg(target_os = "linux")]
const SUPERVISOR_MSG_MAGIC: i32 = 0x4f4d_5253;
#[cfg(target_os = "linux")]
const SUPERVISOR_MSG_LEN: usize = 16;
#[cfg(target_os = "linux")]
const SUPERVISOR_HELLO_STATUS: i32 = i32::MIN;

/// How long the supervisor holds adopted children past the
/// phase exit waiting for the recorder's release/kill
/// decision before giving up and exiting (mirroring the
/// phase status, helpers unharmed). The decision normally
/// lands within one [`POLL_INTERVAL`] of the exit report;
/// this bound only fires if the recorder is wedged, so a
/// supervisor (and the playback thread's `Child`) can never
/// leak forever.
#[cfg(target_os = "linux")]
const SUPERVISOR_DECISION_FALLBACK_MS: i64 = 30_000;

#[cfg(target_os = "linux")]
fn parse_supervisor_msg(msg: &[u8]) -> Option<(u32, u32, i32)> {
    if msg.len() < SUPERVISOR_MSG_LEN {
        return None;
    }
    let field = |i: usize| -> Option<i32> {
        Some(i32::from_ne_bytes(msg[i * 4..i * 4 + 4].try_into().ok()?))
    };
    if field(0)? != SUPERVISOR_MSG_MAGIC {
        return None;
    }
    Some((field(1)? as u32, field(2)? as u32, field(3)?))
}

/// Linux supervisor: a lightweight process between the
/// recorder and the phase child that holds the
/// child-subreaper flag past the phase child's exit, closing
/// the daemonise-and-exit-inside-one-sweep-interval escape.
///
/// Shape: `spawn_dotnet` creates a control socketpair and
/// arms a `pre_exec` hook on the phase `Command`. std has
/// already applied cwd/env/stdio/process-group in the forked
/// child when the hook runs, so the hook forks once more:
///
/// - the original forked process becomes the supervisor. It
///   is the `Child` the recorder holds (its pid is the
///   tracker root and the process-group leader when one was
///   requested), it sets `PR_SET_CHILD_SUBREAPER` before
///   forking so every orphaned descendant of the phase —
///   `setsid` daemons included, whenever their intermediate
///   parent dies — is adopted by it rather than init, and it
///   waits for the phase child. If no adopted children are
///   live at phase exit it exits at once, mirroring the
///   phase status (exit code, or re-raising the signal), so
///   an ordinary phase pays no delay. If adopted children
///   are live it reports the phase exit on the control
///   socket and holds them until [`wait_child`] decides:
///   pending stop/timeout kills them while they are still
///   the supervisor's children (final sweep + enumeration
///   cannot miss them); normal completion releases the
///   supervisor, which exits mirroring the status and lets
///   the detached helpers reparent to init, unharmed.
/// - the new fork returns from the hook and std execs
///   `dotnet` in it, inheriting exactly the cwd/env/stdio/
///   group the `Command` specified. It is deliberately not
///   a subreaper itself, so orphans adopt straight to the
///   supervisor even while the phase lives (a script
///   clearing its own subreaper flag therefore changes
///   nothing), and it carries `PR_SET_PDEATHSIG=SIGTERM`
///   against the supervisor so a killed supervisor cannot
///   orphan a running script. The supervisor carries
///   `PR_SET_PDEATHSIG=SIGKILL` against the recorder (it
///   ignores SIGTERM/SIGINT/SIGQUIT/job-control signals, so
///   terminal Ctrl-C reaches the script and the recorder
///   but cannot kill the holder mid-decision; every
///   recorder kill path uses SIGKILL).
///
/// The flag is on the supervisor, deliberately not on the
/// recorder: marking the recorder would adopt orphans from
/// every other launch it makes (opened files, scheduler
/// helpers), leaving zombies nobody reaps — or forcing a
/// generic `waitpid(-1)` reaper that could steal the exit
/// status of an unrelated direct child. Scoped to the
/// supervisor, adoption covers only the script's subtree,
/// the recorder's other children and their exit statuses
/// are untouched, and there is no process-global state to
/// restore. The one cost is inside the script's tree:
/// adopted orphans that exit while the supervisor lives
/// become its zombies until it reaps them (it does, at phase
/// exit and while holding) or exits — they were never the
/// script's direct children, so no `Process` exit status it
/// could collect is affected.
///
/// Safety of the fork: the supervisor branch runs in a
/// forked copy of a multithreaded process, so it uses only
/// async-signal-safe libc calls on stack buffers — no
/// allocation, no locks, no panics — and `_exit`s. It closes
/// every inherited fd except the control socket (stdio
/// included, so pipe EOF still means phase+helpers closed
/// it; the std spawn error pipe included, so `spawn()`
/// returns on the phase exec instead of blocking on the
/// supervisor). The control socket is `SOCK_CLOEXEC`, so the
/// script and its helpers never inherit it. A failed
/// socketpair degrades to arming the phase child itself as
/// subreaper (the previous behaviour); a failed `prctl`
/// (ancient kernel) degrades to polling-only tracking;
/// neither fails the spawn.
#[cfg(target_os = "linux")]
fn arm_linux_supervisor(cmd: &mut Command) -> Option<(i32, i32)> {
    use std::os::unix::process::CommandExt as _;
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: socketpair into a 2-element array we own.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    } != 0
    {
        arm_linux_child_backstops(cmd);
        return None;
    }
    // Keep both ends above stdio: the supervisor closes
    // 0/1/2, and a control fd aliasing one of them would be
    // closed (or kept as a fake stdio) by mistake.
    for fd in &mut fds {
        if *fd <= 2 {
            // SAFETY: fcntl dup of an fd we own.
            let dup = unsafe { libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 3) };
            if dup < 0 {
                // SAFETY: closing fds we own.
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                arm_linux_child_backstops(cmd);
                return None;
            }
            // SAFETY: closing the original we own.
            unsafe { libc::close(*fd) };
            *fd = dup;
        }
    }
    let (recorder_fd, child_fd) = (fds[0], fds[1]);
    // Recorder end non-blocking: wait_child polls it.
    // SAFETY: fcntl on an fd we own.
    unsafe {
        let flags = libc::fcntl(recorder_fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(recorder_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: pre_exec runs in the forked child before exec;
    // supervisor_pre_exec uses only async-signal-safe calls
    // in the supervisor branch and returns Ok in the phase
    // branch for std to exec.
    unsafe {
        cmd.pre_exec(move || supervisor_pre_exec(child_fd, parent_pid));
    }
    Some((recorder_fd, child_fd))
}

/// Previous Linux backstop, kept as the degradation path
/// when no control socketpair could be created: the phase
/// child itself is the subreaper (adoption then only lasts
/// while it lives) and dies with the spawning thread.
#[cfg(target_os = "linux")]
fn arm_linux_child_backstops(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: pre_exec runs in the forked child before exec; prctl
    // + getppid + raise are all async-signal-safe. The getppid
    // recheck closes the race where the parent died between fork
    // and prctl (then PDEATHSIG would never fire).
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(PR_SET_CHILD_SUBREAPER, 1);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent_pid {
                libc::raise(libc::SIGTERM);
            }
            Ok(())
        });
    }
}

/// The `pre_exec` hook body (Linux supervisor). Runs in the
/// forked child; the phase branch returns `Ok` for std to
/// exec, the supervisor branch never returns. Only
/// async-signal-safe libc calls, stack buffers only.
#[cfg(target_os = "linux")]
fn supervisor_pre_exec(control_fd: i32, parent_pid: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: prctl/getppid/raise/fork are async-signal-safe.
    // The getppid recheck closes the race where the recorder
    // died between fork and prctl (then PDEATHSIG would never
    // fire). Subreaper is set before the phase fork so no
    // orphan can slip past to init in between.
    let supervisor_pid = unsafe {
        libc::prctl(PR_SET_CHILD_SUBREAPER, 1);
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if libc::getppid() != parent_pid {
            libc::raise(libc::SIGKILL);
        }
        libc::getpid()
    };
    // SAFETY: fork in the pre_exec child; both branches use
    // only async-signal-safe calls from here.
    let phase_pid = unsafe { libc::fork() };
    if phase_pid < 0 {
        // SAFETY: reading errno right after the failed fork.
        let errno = unsafe { *libc::__errno_location() };
        return Err(std::io::Error::from_raw_os_error(errno));
    }
    if phase_pid == 0 {
        // Phase branch: die if the supervisor dies, drop the
        // control socket, let std exec dotnet.
        // SAFETY: prctl/getppid/raise/close are
        // async-signal-safe.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != supervisor_pid {
                libc::raise(libc::SIGTERM);
            }
            libc::close(control_fd);
        }
        return Ok(());
    }
    // Supervisor branch: never returns.
    supervisor_main(control_fd, parent_pid, supervisor_pid, phase_pid)
}

/// Supervisor body: report hello, wait the phase child,
/// hold adopted children for the recorder's decision when
/// any are live, exit mirroring the phase status.
/// Async-signal-safe calls only; `_exit`s.
#[cfg(target_os = "linux")]
fn supervisor_main(
    control_fd: i32,
    parent_pid: libc::pid_t,
    supervisor_pid: libc::pid_t,
    phase_pid: libc::pid_t,
) -> ! {
    // SAFETY: every call below is async-signal-safe (signal,
    // write, close/close_range, waitpid, poll, read, kill,
    // raise, _exit) on stack buffers; no allocation, locks,
    // or panics in this forked copy of a multithreaded
    // process.
    unsafe {
        // Terminal/job-control signals are for the script and
        // the recorder; the holder must survive them to keep
        // adopted children attributable. Recorder kill paths
        // use SIGKILL, and PDEATHSIG is SIGKILL, so ignoring
        // SIGTERM orphans nothing.
        for sig in [
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGHUP,
            libc::SIGTERM,
            libc::SIGPIPE,
        ] {
            libc::signal(sig, libc::SIG_IGN);
        }
        supervisor_write_msg(
            control_fd,
            supervisor_pid,
            phase_pid,
            SUPERVISOR_HELLO_STATUS,
        );
        // Close stdio and every inherited fd except the
        // control socket: pipe EOF must mean the phase and
        // its helpers closed the pipe, and std's spawn error
        // pipe must close so spawn() returns on phase exec.
        libc::close(0);
        libc::close(1);
        libc::close(2);
        if control_fd > 3 {
            libc::syscall(libc::SYS_close_range, 3u32, (control_fd - 1) as u32, 0u32);
        }
        if libc::syscall(
            libc::SYS_close_range,
            (control_fd + 1) as u32,
            u32::MAX,
            0u32,
        ) != 0
        {
            // Pre-5.9 kernel: bounded close loop (the error
            // pipe is a low fd and closes early in the sweep).
            let mut fd = 3;
            while fd < 65536 {
                if fd != control_fd {
                    libc::close(fd);
                }
                fd += 1;
            }
        }
        // Wait the phase child specifically: adopted orphans
        // that exit meanwhile stay zombies until the reap
        // below, bounded by the phase.
        let mut status: libc::c_int = 0;
        loop {
            let waited = libc::waitpid(phase_pid, &mut status, 0);
            if waited == phase_pid {
                break;
            }
            if waited < 0 && *libc::__errno_location() != libc::EINTR {
                status = 127 << 8;
                break;
            }
        }
        if !supervisor_reap_adopted() {
            supervisor_exit_mirroring(status);
        }
        // Adopted children are live: report the phase exit
        // and hold them for the recorder's decision. Release
        // byte, control EOF, recorder death, all adopted
        // children exiting, or the fallback bound end the
        // hold; a pending stop/timeout instead kills this
        // supervisor (SIGKILL) as part of the tree kill,
        // after the final sweep recorded the adoptees.
        supervisor_write_msg(control_fd, supervisor_pid, phase_pid, status);
        let mut waited_ms: i64 = 0;
        loop {
            if libc::getppid() != parent_pid {
                break;
            }
            let mut pfd = libc::pollfd {
                fd: control_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = libc::poll(&mut pfd, 1, 20);
            if ready > 0 && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut byte = [0u8; 1];
                // Any byte is the release; EOF (0) means the
                // recorder let go. Either ends the hold.
                let _ = libc::read(control_fd, byte.as_mut_ptr() as *mut libc::c_void, 1);
                break;
            }
            if !supervisor_reap_adopted() {
                break;
            }
            waited_ms += 20;
            if waited_ms >= SUPERVISOR_DECISION_FALLBACK_MS {
                break;
            }
        }
        supervisor_exit_mirroring(status);
    }
}

/// Write one control message, retrying short writes/EINTR.
/// Best-effort: a dead recorder is handled by PDEATHSIG/EOF.
#[cfg(target_os = "linux")]
unsafe fn supervisor_write_msg(
    control_fd: i32,
    supervisor_pid: libc::pid_t,
    phase_pid: libc::pid_t,
    status: i32,
) {
    let fields = [SUPERVISOR_MSG_MAGIC, supervisor_pid, phase_pid, status];
    let mut bytes = [0u8; SUPERVISOR_MSG_LEN];
    let mut i = 0;
    while i < 4 {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&fields[i].to_ne_bytes());
        i += 1;
    }
    let mut sent = 0usize;
    while sent < SUPERVISOR_MSG_LEN {
        // SAFETY: write on the control socket, stack buffer.
        let n = unsafe {
            libc::write(
                control_fd,
                bytes[sent..].as_ptr() as *const libc::c_void,
                SUPERVISOR_MSG_LEN - sent,
            )
        };
        if n > 0 {
            sent += n as usize;
        } else if n < 0 && unsafe { *libc::__errno_location() } == libc::EINTR {
            continue;
        } else {
            break;
        }
    }
}

/// Reap exited adopted children; returns whether any adopted
/// child is still live. `waitpid(-1, WNOHANG)`: 0 means
/// children exist but none exited, -1/ECHILD means none.
#[cfg(target_os = "linux")]
unsafe fn supervisor_reap_adopted() -> bool {
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid on our own (adopted) children.
        let waited = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if waited > 0 {
            continue;
        }
        return waited == 0;
    }
}

/// Exit exactly as the phase child did: same exit code, or
/// re-raise the same signal (reset to default first — the
/// supervisor ignores several) so the recorder's
/// `ExitStatus` is indistinguishable from waiting the phase
/// child directly.
#[cfg(target_os = "linux")]
unsafe fn supervisor_exit_mirroring(status: libc::c_int) -> ! {
    // SAFETY: signal/raise/_exit are async-signal-safe.
    unsafe {
        if libc::WIFEXITED(status) {
            libc::_exit(libc::WEXITSTATUS(status));
        }
        if libc::WIFSIGNALED(status) {
            let sig = libc::WTERMSIG(status);
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
            libc::_exit(128 + sig);
        }
        libc::_exit(127);
    }
}

/// Spawn failed after the supervisor may have forked (phase
/// exec error): the hello names the supervisor, which exits
/// once the failed phase child does — reap it specifically
/// so no zombie leaks per failed probe. Bounded; a missing
/// hello (pre_exec failed before the fork, std already
/// reaped that child) is EOF and nothing to reap. Only ever
/// waits the named supervisor pid, never `waitpid(-1)`, so
/// no unrelated child's status can be stolen.
#[cfg(target_os = "linux")]
fn reap_supervisor_after_spawn_error(control_fd: i32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf: Vec<u8> = Vec::new();
    let mut supervisor_pid: Option<u32> = None;
    while supervisor_pid.is_none() && Instant::now() < deadline {
        let mut pfd = libc::pollfd {
            fd: control_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll/read on the control socket we own.
        let ready = unsafe { libc::poll(&mut pfd, 1, 50) };
        if ready <= 0 {
            continue;
        }
        let mut chunk = [0u8; 64];
        let n = unsafe {
            libc::read(
                control_fd,
                chunk.as_mut_ptr() as *mut libc::c_void,
                chunk.len(),
            )
        };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        while buf.len() >= SUPERVISOR_MSG_LEN {
            let msg: Vec<u8> = buf.drain(..SUPERVISOR_MSG_LEN).collect();
            if let Some((supervisor, _, _)) = parse_supervisor_msg(&msg) {
                supervisor_pid = Some(supervisor);
            }
        }
    }
    let Some(supervisor_pid) = supervisor_pid else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid/kill on the supervisor we spawned.
        let waited =
            unsafe { libc::waitpid(supervisor_pid as libc::pid_t, &mut status, libc::WNOHANG) };
        if waited == supervisor_pid as libc::pid_t {
            return;
        }
        if Instant::now() >= deadline {
            // SAFETY: as above; then reap blocking (EINTR-safe).
            unsafe {
                libc::kill(supervisor_pid as libc::pid_t, libc::SIGKILL);
                while libc::waitpid(supervisor_pid as libc::pid_t, &mut status, 0) < 0
                    && *libc::__errno_location() == libc::EINTR
                {}
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Windows backstop for a hard kill of the recorder (Task Manager
/// "End task", `TerminateProcess`): no handler can run then, so the
/// child is assigned to a Job Object with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The job handle is kept in a
/// process-lifetime list and never closed explicitly — the OS closes
/// it when this process exits for any reason, which terminates the
/// child and every descendant it spawned into the job. Handles
/// accumulate one per `dotnet` phase (probe/build/run), which is
/// bounded by how often a macro runs C# and is the price of not
/// killing still-running grandchildren when a phase merely finishes.
/// Assignment happens right after spawn (std cannot create the
/// child suspended and resume it), so a grandchild forked in that
/// sub-millisecond window can escape the job — the interrupt path's
/// [`kill_tree`] still covers the graceful-stop cases. Any failure
/// here degrades to the previous behaviour (no job), never to a
/// failed spawn.
///
/// This is deliberately the ONLY macro-launched child put in a job
/// (audited 2026-12-16). It is also the only one playback waits on
/// and owns: a script the macro is running, whose descendants
/// inherit the job. Every other macro launch is detached by design
/// and must stay that way — `OPEN FILE` / `OPEN WEBSITE` go through
/// `ShellExecuteW` (`backends::windows::shell_execute`), matching
/// the specified `Process.Start`: the opened program/document is
/// the user's to keep using, so kill-on-close would terminate it
/// (unsaved work included) on every normal recorder exit, not just
/// on a crash; `ShellExecuteW` also returns no process handle to
/// assign. `CONNECT VPN` (`RasDialDlg`) and `SHUTDOWN`
/// (`ExitWindowsEx`) spawn no child at all. The remaining spawns in
/// the tree are short-lived system tools that are waited on with a
/// timeout (scheduler `schtasks`/`crontab`, `systemctl`/`nmcli`,
/// `scutil`/`osascript`, `xdg-open`/`open` launchers) or intentional
/// survivors (elevated relaunch, sibling launcher, Linux clipboard
/// helper) — none is a macro-owned helper a job should reap.
#[cfg(windows)]
fn assign_to_kill_on_close_job(child: &Child) {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    static JOB_HANDLES: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

    // SAFETY: all handles are freshly created or borrowed from the
    // live `Child`; the job handle is stored (never closed) on
    // success and closed on every failure path.
    unsafe {
        let Ok(job) = CreateJobObjectW(None, windows::core::PCWSTR::null()) else {
            return;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .is_ok();
        let assigned =
            configured && AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())).is_ok();
        if assigned {
            JOB_HANDLES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(job.0 as usize);
        } else {
            let _ = windows::Win32::Foundation::CloseHandle(job);
        }
    }
}

#[cfg(not(windows))]
fn assign_to_kill_on_close_job(_child: &Child) {}

/// Clear the owner bits from the `dotnet` child's umask.
///
/// The child inherits this process's mask, so under an extreme
/// umask (`0777`, or `0277` stripping owner write) everything
/// `dotnet` creates — the build's `obj`/`bin` trees and NuGet
/// caches inside the throwaway project, the DLL the run phase
/// then reads back, any first-run state under the profile —
/// is minted `0000`/`0500` and the build fails inside MSBuild
/// even though the temp dir and project files were healed.
/// Healing afterwards cannot work: the build needs those
/// directories writable while it runs. Clamp instead, in the
/// forked child (reading the current mask in this
/// multithreaded parent would race other threads creating
/// files): only the owner bits are cleared, so a normal mask
/// (`0022`, `0027`, `0077`) passes through unchanged and
/// group/other restrictions the user chose are preserved —
/// including for files the script itself creates in the run
/// phase, which keep every restriction except the owner
/// lockout that made `RUN CSHARP` unusable. Registered before
/// the Linux supervisor hook, so the supervisor and the phase
/// child it forks both inherit the clamped mask; std runs
/// every registered `pre_exec` hook in order.
#[cfg(unix)]
fn arm_child_umask(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: pre_exec runs in the forked child before exec;
    // umask is async-signal-safe and has no preconditions.
    unsafe {
        cmd.pre_exec(|| {
            let mask = libc::umask(0);
            libc::umask(mask & 0o077);
            Ok(())
        });
    }
}

/// Spawn a `dotnet` phase child: install the interrupt
/// handler, arm the Linux supervisor (elsewhere the
/// die-with-parent backstop is the job object / nothing),
/// start the descendant tracker (Linux/macOS), and register
/// the child (with its temp dir, when it has one) for
/// interrupt cleanup. On Linux the returned `Child` is the
/// supervisor process and the phase child is its child (see
/// `arm_linux_supervisor`); the supervisor mirrors the phase
/// exit status, so callers wait it exactly as before. The
/// caller must `clear_active_child` once the child is waited
/// on, and pass the tracker to [`wait_child`].
///
/// `own_process_group` puts the child in a fresh process group
/// (Unix `setpgid` in the child before exec) so [`kill_tree`] can
/// reach daemonised/reparented grandchildren; see there for when
/// it must stay off (run phase on a terminal). No-op off Unix,
/// where the job object / ppid enumeration cover the tree.
fn spawn_dotnet(
    cmd: &mut Command,
    temp_dir: Option<PathBuf>,
    own_process_group: bool,
) -> std::io::Result<(Child, DescendantTracker)> {
    crate::interrupt::install();
    #[cfg(unix)]
    arm_child_umask(cmd);
    #[cfg(target_os = "linux")]
    let (control_fd, control_child_fd) = match arm_linux_supervisor(cmd) {
        Some((recorder_fd, child_fd)) => (Some(recorder_fd), Some(child_fd)),
        None => (None, None),
    };
    #[cfg(not(target_os = "linux"))]
    let control_fd: Option<i32> = None;
    #[cfg(unix)]
    if own_process_group {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = own_process_group;
    let spawn_result = cmd.spawn();
    // Our copy of the supervisor's end closes either way, so
    // control EOF means the supervisor is really gone.
    #[cfg(target_os = "linux")]
    if let Some(fd) = control_child_fd {
        // SAFETY: closing our copy of the control socket end.
        unsafe { libc::close(fd) };
    }
    let child = match spawn_result {
        Ok(child) => child,
        Err(e) => {
            // The supervisor may have forked before the phase
            // exec failed; reap it so no zombie leaks.
            #[cfg(target_os = "linux")]
            if let Some(fd) = control_fd {
                reap_supervisor_after_spawn_error(fd);
                // SAFETY: closing the control socket we own.
                unsafe { libc::close(fd) };
            }
            return Err(e);
        }
    };
    assign_to_kill_on_close_job(&child);
    let tracker = DescendantTracker::start(child.id(), control_fd);
    register_active_child(
        child.id(),
        temp_dir,
        own_process_group,
        Some(tracker.shared()),
    );
    Ok((child, tracker))
}

/// One installed .NET runtime: framework name + (major, minor) version.
#[derive(Debug, PartialEq, Eq, Clone)]
struct Runtime {
    framework: String,
    major: u32,
    minor: u32,
}

fn parse_runtime_line(line: &str) -> Option<Runtime> {
    // `Microsoft.NETCore.App 8.0.11 [/usr/share/dotnet/shared/...]`
    let mut parts = line.split_whitespace();
    let framework = parts.next()?.to_string();
    let version = parts.next()?;
    let mut nums = version.split('.');
    let major: u32 = nums.next()?.parse().ok()?;
    let minor: u32 = nums.next().unwrap_or("0").parse().ok()?;
    Some(Runtime {
        framework,
        major,
        minor,
    })
}

/// Parse one `dotnet --list-sdks` line (`8.0.404 [/usr/share/dotnet/sdk]`)
/// into `((major, minor, patch), version_token)`. The token is the
/// full version string when it is safe to embed in a `global.json`
/// pin (see [`write_throwaway_project`]); a token with unexpected
/// characters still counts as an installed SDK for target-framework
/// selection, it just cannot be pinned.
fn parse_sdk_line(line: &str) -> Option<((u32, u32, u32), Option<String>)> {
    let version = line.split_whitespace().next()?;
    let mut nums = version.split('.');
    let major: u32 = nums.next()?.parse().ok()?;
    // Minor/patch may carry a preview suffix (`9.0.100-preview.1`
    // splits cleanly; a hypothetical `9.0-preview` would not parse
    // whole).
    let minor: u32 = nums.next().unwrap_or("0").split('-').next()?.parse().ok()?;
    let patch: u32 = nums
        .next()
        .unwrap_or("0")
        .split(['-', '+'])
        .next()?
        .parse()
        .unwrap_or(0);
    let token = valid_sdk_version_token(version).then(|| version.to_string());
    Some(((major, minor, patch), token))
}

/// Whether an SDK version token (`8.0.404`, `9.0.100-preview.7.1`)
/// may be embedded verbatim in the throwaway project's
/// `global.json`. Anything else (quotes, braces, whitespace — a
/// broken or hostile `dotnet` wrapper printing junk) is refused, so
/// the pin can never break out of its JSON string.
fn valid_sdk_version_token(version: &str) -> bool {
    version.len() >= 5
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version.matches('.').count() >= 2
        && !version.contains("..")
        && !version.ends_with(['.', '-', '+'])
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// Pick the target framework from the installed runtimes and SDKs:
/// newest `Microsoft.WindowsDesktop.App` (the desktop UI-capable)
/// wins, else newest `Microsoft.NETCore.App`, capped at the newest
/// SDK version (an SDK cannot build a newer target — `NETSDK1045`
/// — even when a newer runtime is installed by another app).
/// Returns `(tfm, use_windows_forms, roll_forward)`, where
/// `roll_forward` says no runtime of the chosen framework matches
/// the target version exactly, so the run needs
/// `DOTNET_ROLL_FORWARD=LatestMajor` to execute on the newer
/// runtime. `None` when no usable runtime is installed; the
/// caller checks for a missing SDK separately.
fn select_target_framework(
    runtimes: &[Runtime],
    sdks: &[(u32, u32)],
) -> Option<(String, bool, bool)> {
    let best = |framework: &str| {
        runtimes
            .iter()
            .filter(|r| r.framework == framework)
            .max_by_key(|r| (r.major, r.minor))
    };
    let (framework, use_windows_forms) = if best("Microsoft.WindowsDesktop.App").is_some() {
        ("Microsoft.WindowsDesktop.App", true)
    } else {
        ("Microsoft.NETCore.App", false)
    };
    let runtime = best(framework)?;
    let (mut major, mut minor) = (runtime.major, runtime.minor);
    if let Some(&(sdk_major, sdk_minor)) = sdks.iter().max() {
        if (sdk_major, sdk_minor) < (major, minor) {
            (major, minor) = (sdk_major, sdk_minor);
        }
    }
    let roll_forward = !runtimes
        .iter()
        .any(|r| r.framework == framework && (r.major, r.minor) == (major, minor));
    let suffix = if use_windows_forms { "-windows" } else { "" };
    Some((
        format!("net{major}.{minor}{suffix}"),
        use_windows_forms,
        roll_forward,
    ))
}

fn csproj(tfm: &str, use_windows_forms: bool) -> String {
    let winforms = if use_windows_forms {
        "    <UseWindowsForms>true</UseWindowsForms>\n"
    } else {
        ""
    };
    format!(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <OutputType>Exe</OutputType>\n    <TargetFramework>{tfm}</TargetFramework>\n    <Nullable>disable</Nullable>\n    <ImplicitUsings>disable</ImplicitUsings>\n    <AssemblyName>run</AssemblyName>\n{winforms}  </PropertyGroup>\n</Project>\n"
    )
}

/// Write one throwaway-project file owner-only (`0600`).
///
/// Plain `fs::write` mints `0666 & ~umask`: under an extreme
/// umask (`0777`, or `0277` stripping owner write) the project
/// files landed `0000`/`0400` inside the healed `0700` temp
/// dir, so `dotnet` could not read the script/project/config
/// it was asked to build and every `RUN CSHARP` failed. Create
/// with `0600` requested and heal through the open handle
/// (`fchmod`, no path race) before any content lands, so the
/// mask cannot strip owner access and group/other are never
/// granted — the script source stays private even if the temp
/// dir's mode is later loosened. `create_new`: the directory
/// was just created empty by [`fresh_temp_dir`], so an
/// existing entry (or a swapped-in symlink) is an error, never
/// followed. Off Unix the per-user temp dir ACL already
/// scopes access, so this is a plain write.
fn write_project_file(path: PathBuf, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(contents.as_bytes())
    }
    #[cfg(not(unix))]
    std::fs::write(path, contents)
}

/// Write the throwaway project into `dir`: the script, its project
/// file, and the stop-search files that keep folder-based build
/// customisation in parent folders out of the build (see the module
/// docs). MSBuild imports the *nearest* `Directory.Build.props` /
/// `.targets` and `Directory.Packages.props` found walking up from
/// the project folder, and the compiler reads `.editorconfig` the
/// same way, so an empty file in the project folder itself stops
/// each search before it reaches a parent — including a shared temp
/// directory another local user can write to. The build command
/// also passes the import-disabling properties and
/// `-noautoresponse` (for `Directory.Build.rsp`, which has no
/// stop-search file), so the two nets cover each other's gaps.
/// `sdk_version`, when known, is pinned in `global.json`: the host
/// otherwise applies the nearest `global.json` above the project
/// folder, which could select a different (or missing) SDK than
/// the one the probe just measured the target framework against.
/// The project's own `nuget.config` likewise closes NuGet's
/// upward search: `<clear />` drops package sources, fallback
/// folders, audit sources and package source mapping inherited
/// from parent folders (and the user profile) — clearing package
/// sources alone left an inherited audit source for restore's
/// vulnerability audit to contact, and inherited mapping naming
/// sources that no longer exist — automatic restore is
/// re-enabled in case an inherited config disabled it, and the
/// global packages folder is pinned inside the throwaway
/// project so restore neither reads a cache another config
/// redirected it to nor writes into a shared one. After the
/// clear, the stock nuget.org source is re-added with source
/// mapping limited to the framework reference/host packs: the
/// project declares no package references, but a target older
/// than the SDK needs its targeting packs downloaded (see the
/// module docs). The build command additionally points the
/// package and http caches at the project folder via the
/// environment, which overrides config values outright.
fn write_throwaway_project(
    dir: &std::path::Path,
    code: &str,
    tfm: &str,
    use_windows_forms: bool,
    sdk_version: Option<&str>,
) -> std::io::Result<()> {
    write_project_file(dir.join("Program.cs"), code)?;
    write_project_file(dir.join("run.csproj"), &csproj(tfm, use_windows_forms))?;
    const EMPTY_PROJECT: &str = "<Project>\n</Project>\n";
    for name in [
        "Directory.Build.props",
        "Directory.Build.targets",
        "Directory.Packages.props",
    ] {
        write_project_file(dir.join(name), EMPTY_PROJECT)?;
    }
    write_project_file(dir.join(".editorconfig"), "root = true\n")?;
    write_project_file(
        dir.join("nuget.config"),
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <configuration>\n  \
           <packageSources>\n    <clear />\n    \
             <add key=\"nuget.org\" value=\"https://api.nuget.org/v3/index.json\" />\n  \
           </packageSources>\n  \
           <fallbackPackageFolders>\n    <clear />\n  </fallbackPackageFolders>\n  \
           <auditSources>\n    <clear />\n  </auditSources>\n  \
           <packageSourceMapping>\n    <clear />\n    \
             <packageSource key=\"nuget.org\">\n      \
               <package pattern=\"Microsoft.NETCore.App.Ref\" />\n      \
               <package pattern=\"Microsoft.WindowsDesktop.App.Ref\" />\n      \
               <package pattern=\"Microsoft.NETCore.App.Host.*\" />\n    \
             </packageSource>\n  \
           </packageSourceMapping>\n  \
           <packageRestore>\n    \
             <add key=\"enabled\" value=\"True\" />\n    \
             <add key=\"automatic\" value=\"True\" />\n  \
           </packageRestore>\n  \
           <config>\n    \
             <add key=\"globalPackagesFolder\" value=\".nuget-packages\" />\n  \
           </config>\n\
         </configuration>\n",
    )?;
    if let Some(version) = sdk_version {
        write_project_file(
            dir.join("global.json"),
            &format!("{{\n  \"sdk\": {{\n    \"version\": \"{version}\"\n  }}\n}}\n"),
        )?;
    }
    Ok(())
}

/// `dotnet build` diagnostics look like
/// the specification — extract the
/// `"Line N: msg"` form the specified behaviour reports. Lines that do not match
/// are kept verbatim (first 10) so nothing is silently swallowed.
fn parse_compile_errors(build_output: &str) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    for line in build_output.lines() {
        if errors.len() >= 10 {
            break;
        }
        let parsed = if let Some(rest) = line.split_once("): error ") {
            let line_no = rest
                .0
                .rsplit_once('(')
                .and_then(|(_, after)| after.split(',').next())
                .unwrap_or("?");
            let msg = rest.1.split_once(": ").map(|(_, m)| m).unwrap_or(rest.1);
            // MSBuild appends ` [<project path>]` to each diagnostic —
            // the throwaway temp-project path is noise for the user.
            let msg = match msg.rsplit_once(" [") {
                Some((head, tail)) if tail.ends_with(".csproj]") => head,
                _ => msg,
            };
            Some(format!("Line {line_no}: {msg}"))
        } else if line.trim_start().starts_with("error ") || line.contains(": error ") {
            // Location-less MSBuild diagnostic (`error NETSDK1045:
            // ...`, `MSBUILD : error MSB1009: ...`). Matching the
            // diagnostic shape instead of the bare substring keeps
            // log lines that merely mention a path containing
            // "error" (`/home/terror/...`, `error-logs/`) from
            // being reported to the user as compile errors.
            let line = line.trim();
            let line = match line.rsplit_once(" [") {
                Some((head, tail)) if tail.ends_with(".csproj]") => head,
                _ => line,
            };
            Some(line.to_string())
        } else {
            None
        };
        // `dotnet build` repeats every diagnostic in its failure
        // summary; show each distinct error once.
        if let Some(parsed) = parsed {
            if !errors.contains(&parsed) {
                errors.push(parsed);
            }
        }
    }
    errors
}

/// Decode captured build output for [`parse_compile_errors`].
/// Lossy: a localised SDK or a temp path in a legacy Windows code
/// page can put non-UTF-8 bytes in the output, and one such byte
/// must not discard every diagnostic (the user would get a bare
/// "build failed" instead of the `Line N` errors).
fn lossy_build_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Drain a piped child stream on a thread, keeping at most `cap`
/// bytes and discarding the excess so the child never blocks on a
/// full pipe. The kept bytes arrive on the returned channel at
/// pipe EOF. Used for the probe lists and the build output, so a
/// spewing child must not grow memory (or, as the build output
/// once did via an uncapped log file, the temp filesystem)
/// without bound.
///
/// Overflow keeps the head and the tail, half the cap each, not
/// the head alone: the probe lists sit at the start of their
/// output, but build diagnostics sit at the end (the inline
/// diagnostic after any warning spew, and its failure-summary
/// repeat last of all) — a head-only cap discarded both once a
/// script made the build print more than the cap before failing,
/// and the user got a bare "build failed" with no line or
/// message. The two halves are joined at a line boundary (the
/// tail's first partial line is dropped) so the splice cannot
/// fabricate a merged line. Output within the cap is returned
/// byte-for-byte.
fn spawn_capped_drain<R: std::io::Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let (head_cap, tail_cap) = if cap < 2 {
            (cap, 0)
        } else {
            (cap / 2, cap - cap / 2)
        };
        let mut head: Vec<u8> = Vec::new();
        // Tail as a chunk deque: trimming a flat buffer's front on
        // every read would memmove megabytes per chunk once the
        // tail is full.
        let mut tail: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
        let mut tail_len = 0usize;
        let mut total = 0usize;
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total += n;
                    if head.len() < head_cap {
                        let keep = (head_cap - head.len()).min(n);
                        head.extend_from_slice(&chunk[..keep]);
                    }
                    if tail_cap > 0 {
                        if n >= tail_cap {
                            tail.clear();
                            tail.push_back(chunk[n - tail_cap..n].to_vec());
                            tail_len = tail_cap;
                        } else {
                            tail.push_back(chunk[..n].to_vec());
                            tail_len += n;
                            while tail_len > tail_cap {
                                let excess = tail_len - tail_cap;
                                let front = tail.front_mut().expect("tail_len > 0");
                                if front.len() <= excess {
                                    tail_len -= front.len();
                                    tail.pop_front();
                                } else {
                                    front.drain(..excess);
                                    tail_len -= excess;
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut buf = head;
        if total > buf.len() {
            // Bytes past the head live in the tail ring. Within
            // the cap they are exactly the remainder; past it the
            // tail is the last `tail_cap` bytes, joined after a
            // separator newline (one tail byte is dropped to pay
            // for it, keeping the result within `cap`).
            let tail_bytes: Vec<u8> = tail.into_iter().flatten().collect();
            if total <= cap {
                let remainder = total - buf.len();
                buf.extend_from_slice(&tail_bytes[tail_bytes.len() - remainder..]);
            } else if !tail_bytes.is_empty() {
                buf.push(b'\n');
                let tail_bytes = &tail_bytes[1..];
                // Start the tail at a line boundary when it has
                // one: its first line is the truncated remainder
                // of a line whose start was discarded.
                let tail_bytes = match tail_bytes.iter().position(|&b| b == b'\n') {
                    Some(nl) => &tail_bytes[nl + 1..],
                    None => tail_bytes,
                };
                buf.extend_from_slice(tail_bytes);
            }
        }
        let _ = tx.send(buf);
    });
    rx
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "openrecorder-csharp-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    // The project holds the user's script source. Create it
    // private (0700) on Unix: the default mode under a typical
    // umask leaves it world-readable in a shared /tmp for the
    // whole build+run. (Windows temp dirs are per-user already.)
    // `mkdir`'s mode is masked by the process umask, so heal
    // the directory this call just created back to exactly
    // 0700 — under an extreme umask (0777, or 0277 stripping
    // owner write) it would otherwise land 0000/0500 and the
    // project write would fail before `dotnet` even started.
    // The name is unique to this call and creation fails if
    // anything already sits there, so no existing directory
    // or symlink target is ever chmod-ed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        crate::settings_store::heal_freshly_created_dir_mode(&dir, true);
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

enum WaitOutcome {
    Finished(std::process::ExitStatus),
    Stopped,
    TimedOut,
}

/// Wait on a child, polling the playback stop flag; kills the child on
/// stop or on `timeout` (when `Some`). The child is waited on afterwards
/// so no zombie is left behind. The descendant tracker is stopped on
/// every outcome: on stop/timeout its recorded descendants are killed
/// too (the `setsid` net — run after `kill_tree` so the poller
/// can still record anything forked during the tree kill); on normal
/// completion the record is discarded and nothing extra is killed.
///
/// A stop/timeout that is already pending when the child's exit
/// is observed wins over the exit. The child may have daemonised
/// a `setsid` grandchild and exited inside one poll interval,
/// after the user pressed stop (or the timeout expired) but
/// before this loop next checked: treating that as normal
/// completion discarded the tracker record and let the daemon
/// escape to init even though stop/timeout had been requested
/// while the phase was still running. The recorded descendants
/// (starttime-pinned) and any process-group members are killed
/// exactly as on the live-child stop/timeout paths; only a
/// genuinely unrequested completion leaves detached helpers
/// running.
fn wait_child(
    child: &mut Child,
    is_stopped: &dyn Fn() -> bool,
    timeout: Option<Duration>,
    own_process_group: bool,
    tracker: &mut DescendantTracker,
) -> WaitOutcome {
    let start = Instant::now();
    let timed_out = |start: Instant| timeout.is_some_and(|t| start.elapsed() >= t);
    loop {
        // Linux supervisor: the phase child exited with
        // adopted children still live and the supervisor is
        // holding them for this decision (see
        // `arm_linux_supervisor`). A stop/timeout pending now
        // kills them while they are still the supervisor's
        // children — the final sweep and enumeration cannot
        // miss a daemon that daemonised and lost its phase
        // child inside one sweep interval. No pending
        // stop/timeout is a genuine normal completion:
        // release the supervisor (it exits mirroring the
        // phase status) and detached helpers survive.
        if tracker.poll_phase_exit() {
            let stopped = is_stopped();
            if stopped || timed_out(start) {
                tracker.scan_now();
                kill_tree(child.id(), own_process_group);
                tracker.stop_and_kill_recorded();
                let _ = child.wait();
                return if stopped {
                    WaitOutcome::Stopped
                } else {
                    WaitOutcome::TimedOut
                };
            }
            tracker.release_supervisor();
            match child.wait() {
                Ok(status) => {
                    tracker.finish();
                    return WaitOutcome::Finished(status);
                }
                Err(_) => {
                    tracker.scan_now();
                    kill_tree(child.id(), own_process_group);
                    tracker.stop_and_kill_recorded();
                    return WaitOutcome::TimedOut;
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let stopped = is_stopped();
                if stopped || timed_out(start) {
                    // The child is already reaped, so there is
                    // no ppid tree to enumerate and its pid must
                    // not be signalled directly; the group id
                    // (the child's pid) still names any group
                    // members it left behind, and the tracker
                    // record names the `setsid` escapees. Scan
                    // first so children forked by a recorded
                    // descendant are recorded through it as a
                    // seed before anything is killed.
                    tracker.scan_now();
                    if own_process_group {
                        kill_process_group(child.id());
                    }
                    tracker.stop_and_kill_recorded();
                    return if stopped {
                        WaitOutcome::Stopped
                    } else {
                        WaitOutcome::TimedOut
                    };
                }
                tracker.finish();
                return WaitOutcome::Finished(status);
            }
            Ok(None) => {}
            Err(_) => {
                // The child's state is unknown; it may still be
                // alive with descendants. Kill like a timeout
                // rather than discarding the record and possibly
                // orphaning a running script.
                tracker.scan_now();
                kill_tree(child.id(), own_process_group);
                tracker.stop_and_kill_recorded();
                let _ = child.wait();
                return WaitOutcome::TimedOut;
            }
        }
        if is_stopped() {
            // Final sweep while the child lives, before any
            // kill: records an adopted instant-daemon orphan
            // even if stop landed before the first poll sweep.
            tracker.scan_now();
            kill_tree(child.id(), own_process_group);
            tracker.stop_and_kill_recorded();
            let _ = child.wait();
            return WaitOutcome::Stopped;
        }
        if timed_out(start) {
            tracker.scan_now();
            kill_tree(child.id(), own_process_group);
            tracker.stop_and_kill_recorded();
            let _ = child.wait();
            return WaitOutcome::TimedOut;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Wait up to `wait` for a drain thread to deliver its tail at pipe
/// EOF, polling the playback stop flag. The child has already exited
/// when this runs, but a grandchild that inherited the pipe can hold
/// it open long past the child's exit; a plain `recv_timeout(wait)`
/// then kept playback finishing (and the crash report, on the
/// non-zero arm) waiting out the full bound even after the user
/// pressed stop. Polling abandons the wait within one poll interval
/// of stop instead — the grandchild is left alone (it may be a
/// detached helper the script meant to leave running), the drain
/// thread stays parked on the pipe until EOF and its send then
/// fails harmlessly, and output already tee'd live is unaffected.
/// `None` means no tail arrived: stop, the bound expiring, or the
/// drain thread dying; callers tell stop apart by re-checking
/// `is_stopped`. A tail that is already (or nearly) ready is still
/// collected even if stop is set, so the normal no-stop path and the
/// EOF-beats-stop race keep their previous behaviour.
fn recv_drain(
    rx: &std::sync::mpsc::Receiver<Vec<u8>>,
    wait: Duration,
    is_stopped: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    use std::sync::mpsc::RecvTimeoutError;
    let deadline = Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return rx.try_recv().ok();
        }
        match rx.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(tail) => return Some(tail),
            Err(RecvTimeoutError::Timeout) => {
                if is_stopped() {
                    return None;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn dotnet_base(cmd: &str) -> Command {
    let mut c = Command::new(dotnet_exe());
    c.arg(cmd);
    // Keep a first-run SDK from stalling on telemetry / first-run
    // experience work; restore stays pinned to the project's own
    // `nuget.config` (inherited sources cleared, only the stock
    // feed for missing targeting packs — see
    // `write_throwaway_project`).
    c.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
    c.env("DOTNET_NOLOGO", "1");
    c.env("DOTNET_SKIP_FIRST_RUN", "1");
    c
}

/// Run one `dotnet --list-*` probe and return its stdout.
/// Spawn + poll (not `output()`): a hung probe must honour
/// playback stop and the probe timeout instead of wedging the
/// worker thread. Stdout is drained on a thread while we poll:
/// reading it only after exit deadlocked a probe that printed
/// more than the ~64 KiB pipe buffer (broken/wrapper SDK,
/// spewed warnings) — the child blocked on write, we blocked
/// on wait, and the script died 30 s later as a bogus "probe
/// timed out". Stored output is capped (the lists are a few
/// short lines); excess is drained and discarded so the child
/// never blocks.
fn probe_dotnet_list(
    arg: &str,
    is_stopped: &dyn Fn() -> bool,
) -> Result<Vec<u8>, RunCSharpOutcome> {
    let mut probe = dotnet_base(arg);
    // No stdin: only the run phase needs the terminal
    // (`Console.ReadLine`); a wrapper/broken SDK reading stdin
    // here would eat keystrokes meant for the user or the script.
    probe
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut probe_child, mut probe_tracker) = match spawn_dotnet(&mut probe, None, true) {
        Ok(pair) => pair,
        Err(_) => return Err(RunCSharpOutcome::DotnetMissing),
    };
    let probe_pid = probe_child.id();
    let probe_rx = probe_child
        .stdout
        .take()
        .map(|stdout| spawn_capped_drain(stdout, 1024 * 1024));
    let probe_outcome = wait_child(
        &mut probe_child,
        is_stopped,
        Some(PROBE_TIMEOUT),
        true,
        &mut probe_tracker,
    );
    clear_active_child(probe_pid);
    match probe_outcome {
        WaitOutcome::Stopped => Err(RunCSharpOutcome::Stopped),
        WaitOutcome::TimedOut => Err(RunCSharpOutcome::Error(
            "RUN CSHARP: dotnet probe timed out after 30 seconds".to_string(),
        )),
        WaitOutcome::Finished(status) if !status.success() => Err(RunCSharpOutcome::DotnetMissing),
        // The child has exited; the drain thread finishes at pipe
        // EOF. Bounded anyway: a grandchild that inherited the pipe
        // and holds it open must not wedge playback here (the tree
        // kill on stop/timeout already covers the other arms), and
        // the bound polls stop so pressing stop during the drain
        // abandons it promptly instead of waiting it out.
        WaitOutcome::Finished(_) => {
            match probe_rx.and_then(|rx| recv_drain(&rx, Duration::from_secs(2), is_stopped)) {
                Some(out) => Ok(out),
                None if is_stopped() => Err(RunCSharpOutcome::Stopped),
                None => Ok(Vec::new()),
            }
        }
    }
}

/// Condense a crashed script's stderr for the `ShowMessage` channel:
/// start at the `Unhandled exception.` line when present (earlier
/// stderr is the script's own logging), keep at most 6 lines /
/// 1000 bytes so a spewing script cannot flood the message
/// dialog. The byte cap backs off to a grapheme boundary, so a
/// cluster straddling it drops whole instead of leaving half
/// of itself at the end of the detail.
fn crash_detail(stderr_text: &str) -> String {
    const MAX_DETAIL_BYTES: usize = 1000;
    let start = stderr_text
        .find("Unhandled exception")
        .map(|i| stderr_text[..i].rfind('\n').map(|n| n + 1).unwrap_or(0))
        .unwrap_or(0);
    let mut detail = String::new();
    for line in stderr_text[start..].lines().take(6) {
        if !detail.is_empty() {
            detail.push('\n');
        }
        detail.push_str(line.trim_end());
        if detail.len() >= MAX_DETAIL_BYTES {
            break;
        }
    }
    crate::display_text::grapheme_safe_prefix_bytes(&detail, MAX_DETAIL_BYTES)
        .trim()
        .to_string()
}

/// Which of our own streams a drain thread tees the child's output to.
#[derive(Clone, Copy)]
enum Tee {
    Stdout,
    Stderr,
}

/// Drain a piped child stream on a thread: tee every chunk live to
/// our own stdout/stderr (terminal users see exactly what full
/// inheritance showed, including partial lines) and keep a bounded
/// tail for the caller. Draining concurrently is what keeps a
/// spewing script from deadlocking on the ~64 KiB pipe buffer, and
/// the tail cap keeps it from growing memory unbounded. The tail
/// arrives on the returned channel at pipe EOF.
fn spawn_tee_drain<R: std::io::Read + Send + 'static>(
    mut reader: R,
    tee: Tee,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Write;
        const TAIL_CAP: usize = 64 * 1024;
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    match tee {
                        Tee::Stdout => {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(&chunk[..n]);
                            let _ = out.flush();
                        }
                        Tee::Stderr => {
                            let _ = std::io::stderr().write_all(&chunk[..n]);
                        }
                    }
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > TAIL_CAP {
                        let excess = tail.len() - TAIL_CAP;
                        tail.drain(..excess);
                    }
                }
            }
        }
        let _ = tx.send(tail);
    });
    rx
}

/// The log line for a finished script's captured stdout, if any.
/// On a terminal the tee already showed the output live, so logging
/// it again would double-print. When stdout is not a terminal —
/// the GUI (no console; `Console.WriteLine` was simply lost) or a
/// headless run with stdout redirected — the captured tail goes to
/// stderr, the engine's log channel (`err_line!`), bounded so a
/// spewing script cannot flood the log.
fn stdout_log_message(tail: &[u8], stdout_is_terminal: bool) -> Option<String> {
    if stdout_is_terminal {
        return None;
    }
    let text = String::from_utf8_lossy(tail);
    let text = text.trim_end();
    if text.trim().is_empty() {
        return None;
    }
    const LOG_CAP: usize = 8 * 1024;
    let mut start = text.len().saturating_sub(LOG_CAP);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    Some(format!(
        "openrecorder: RUN CSHARP stdout:\n{}",
        &text[start..]
    ))
}

fn log_stdout_tail(tail: &[u8]) {
    use std::io::IsTerminal;
    if let Some(msg) = stdout_log_message(tail, std::io::stdout().is_terminal()) {
        crate::err_line!("{msg}");
    }
}

/// Execute one `RUN CSHARP` payload. See the module docs for the design.
pub fn run_csharp(code: &str, is_stopped: &dyn Fn() -> bool) -> RunCSharpOutcome {
    // Stop may have landed between the engine's command-boundary check
    // and this command — build/run nothing in that case.
    if is_stopped() {
        return RunCSharpOutcome::Stopped;
    }
    // 1. Probe runtimes and SDKs — also proves `dotnet` exists
    // and is runnable.
    let probe_stdout = match probe_dotnet_list("--list-runtimes", is_stopped) {
        Ok(out) => out,
        Err(outcome) => return outcome,
    };
    let runtimes: Vec<Runtime> = String::from_utf8_lossy(&probe_stdout)
        .lines()
        .filter_map(parse_runtime_line)
        .collect();
    if select_target_framework(&runtimes, &[]).is_none() {
        return RunCSharpOutcome::DotnetMissing;
    }
    // A runtime-only install lists runtimes but cannot build the
    // script. Report the missing SDK plainly instead of letting
    // `dotnet build` fail and dressing that up as a compile error
    // in the user's code. A failed SDK probe is treated the same:
    // the runtime probe already proved the executable runs.
    let sdk_lines: Vec<((u32, u32, u32), Option<String>)> =
        match probe_dotnet_list("--list-sdks", is_stopped) {
            Ok(out) => String::from_utf8_lossy(&out)
                .lines()
                .filter_map(parse_sdk_line)
                .collect(),
            Err(RunCSharpOutcome::Stopped) => return RunCSharpOutcome::Stopped,
            Err(RunCSharpOutcome::Error(msg)) => return RunCSharpOutcome::Error(msg),
            Err(_) => Vec::new(),
        };
    let sdks: Vec<(u32, u32)> = sdk_lines
        .iter()
        .map(|&((major, minor, _), _)| (major, minor))
        .collect();
    // The newest SDK's full version, pinned in the throwaway
    // project's `global.json` so the build uses the SDK the target
    // framework was capped against (see `write_throwaway_project`).
    let newest_sdk_version: Option<String> = sdk_lines
        .iter()
        .max_by_key(|(version, _)| *version)
        .and_then(|(_, token)| token.clone());
    if sdks.is_empty() {
        return RunCSharpOutcome::Error(
            "RUN CSHARP: no .NET SDK found (only the runtime is installed); install a .NET SDK to run C# code"
                .to_string(),
        );
    }
    let Some((tfm, use_windows_forms, roll_forward)) = select_target_framework(&runtimes, &sdks)
    else {
        return RunCSharpOutcome::DotnetMissing;
    };

    // 2. Throwaway project.
    let dir = match fresh_temp_dir() {
        Ok(d) => d,
        Err(e) => {
            return RunCSharpOutcome::Error(format!(
                "RUN CSHARP: could not create temporary directory: {e}"
            ))
        }
    };
    let _cleanup = TempDirGuard { dir: dir.clone() };
    if let Err(e) = write_throwaway_project(
        &dir,
        code,
        &tfm,
        use_windows_forms,
        newest_sdk_version.as_deref(),
    ) {
        return RunCSharpOutcome::Error(format!("RUN CSHARP: could not write project: {e}"));
    }

    // 3. Build, capturing diagnostics through capped pipe drains
    // (drained concurrently, so a chatty build cannot deadlock on
    // a full pipe buffer while we poll; capped, so a spewing
    // build cannot fill the temp filesystem the way the previous
    // uncapped log file let it — only the head and tail, where
    // the diagnostics sit, are ever read back).
    let mut build = dotnet_base("build");
    // No build servers: MSBuild node-reuse workers and the shared
    // compiler server are daemons that outlive `dotnet build` by
    // design — they survive playback stop, keep the throwaway
    // project locked (temp-dir removal then fails silently), and
    // linger for minutes after every RUN CSHARP.
    build.env("MSBUILDDISABLENODEREUSE", "1");
    // NuGet caches inside the throwaway project (see
    // `write_throwaway_project`): the environment overrides any
    // `globalPackagesFolder`/http-cache location a parent folder's
    // or the user profile's `nuget.config` would otherwise impose,
    // so restore cannot read or poison a cache outside the temp
    // project that is deleted with it.
    build.env("NUGET_PACKAGES", dir.join(".nuget-packages"));
    build.env("NUGET_HTTP_CACHE_PATH", dir.join(".nuget-http-cache"));
    build
        .args([
            "-c",
            "Release",
            "--nologo",
            "-v",
            "q",
            "-p:UseSharedCompilation=false",
            // Hermetic build (see `write_throwaway_project`): no
            // folder-based customisation from parent folders of
            // the throwaway project — `Directory.Build.rsp`
            // switches (which can load a logger assembly into the
            // build) and the props/targets/packages imports.
            "-noautoresponse",
            "-p:ImportDirectoryBuildProps=false",
            "-p:ImportDirectoryBuildTargets=false",
            "-p:ImportDirectoryPackagesProps=false",
        ])
        .current_dir(&dir)
        // No stdin, like the probe: only the run phase needs the
        // terminal.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, mut build_tracker) = match spawn_dotnet(&mut build, Some(dir.clone()), true) {
        Ok(pair) => pair,
        Err(_) => return RunCSharpOutcome::DotnetMissing,
    };
    let build_pid = child.id();
    const BUILD_OUTPUT_CAP: usize = 4 * 1024 * 1024;
    let build_stdout_rx = child
        .stdout
        .take()
        .map(|s| spawn_capped_drain(s, BUILD_OUTPUT_CAP));
    let build_stderr_rx = child
        .stderr
        .take()
        .map(|s| spawn_capped_drain(s, BUILD_OUTPUT_CAP));
    let build_outcome = wait_child(
        &mut child,
        is_stopped,
        Some(BUILD_TIMEOUT),
        true,
        &mut build_tracker,
    );
    clear_active_child(build_pid);
    match build_outcome {
        WaitOutcome::Stopped => return RunCSharpOutcome::Stopped,
        WaitOutcome::TimedOut => {
            return RunCSharpOutcome::Error(
                "RUN CSHARP: build timed out after 5 minutes".to_string(),
            )
        }
        WaitOutcome::Finished(status) if !status.success() => {
            // Bounded, stop-polling drains like the other phases:
            // a grandchild holding a build pipe must not wedge
            // playback after the build itself has failed.
            let mut captured = Vec::new();
            for rx in [build_stdout_rx, build_stderr_rx] {
                match rx.and_then(|rx| recv_drain(&rx, Duration::from_secs(2), is_stopped)) {
                    Some(bytes) => captured.extend_from_slice(&bytes),
                    None if is_stopped() => return RunCSharpOutcome::Stopped,
                    None => {}
                }
            }
            let output = lossy_build_output(&captured);
            let mut errors = parse_compile_errors(&output);
            if errors.is_empty() {
                errors.push(format!(
                    "RUN CSHARP: build failed (exit {})",
                    status.code().unwrap_or(-1)
                ));
            }
            return RunCSharpOutcome::CompileError(errors.join("\n"));
        }
        WaitOutcome::Finished(_) => {}
    }

    // 4. Run the built DLL like the specified in-process `Main`
    // (Console output visible, the desktop UI windows open).
    let dll = dir.join("bin").join("Release").join(&tfm).join("run.dll");
    let mut run = dotnet_base(&dll.to_string_lossy());
    if roll_forward {
        // Target was capped at the SDK version and no runtime of
        // that version is installed; let the newer runtime run it.
        run.env("DOTNET_ROLL_FORWARD", "LatestMajor");
    }
    // No `current_dir`: the script inherits this process's working
    // directory, like the in-process `Main` and every other file
    // command (relative paths resolve against the process CWD on
    // every surface — see `macro_path`). Running it in the
    // throwaway project instead made a relative read miss the file
    // in the launch folder and a relative write land in a temp
    // folder deleted on completion, silently. The DLL path above
    // is absolute, and its runtimeconfig/deps sit beside it, so
    // the host needs no particular working directory. Inheriting
    // (rather than naming the captured CWD) also keeps a working
    // directory deleted mid-build behaving like the in-process
    // call instead of failing the spawn as a missing SDK.
    // Stdout and stderr are both piped through tee drains: live to
    // our own streams (terminal users see exactly what full
    // inheritance showed) with a bounded tail kept. The stderr tail
    // lets a crash report the unhandled exception through
    // `ShowMessage` instead of a bare exit code; the stdout tail is
    // logged after the run when stdout is not a terminal, so
    // `Console.WriteLine` output is not silently lost in the GUI,
    // which has no console. Stdin stays inherited.
    run.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Own process group (so stop reaches daemonised grandchildren)
    // unless stdin is a terminal: then the script must stay in the
    // foreground group for `Console.ReadLine`, and stop relies on
    // ppid enumeration plus the descendant tracker on
    // Linux/macOS (see `kill_tree`).
    let run_own_group = {
        use std::io::IsTerminal as _;
        !std::io::stdin().is_terminal()
    };
    let (mut child, mut run_tracker) =
        match spawn_dotnet(&mut run, Some(dir.clone()), run_own_group) {
            Ok(pair) => pair,
            Err(_) => return RunCSharpOutcome::DotnetMissing,
        };
    let run_pid = child.id();
    let stdout_rx = child.stdout.take().map(|s| spawn_tee_drain(s, Tee::Stdout));
    let stderr_rx = child.stderr.take().map(|s| spawn_tee_drain(s, Tee::Stderr));
    let run_outcome = wait_child(
        &mut child,
        is_stopped,
        None,
        run_own_group,
        &mut run_tracker,
    );
    clear_active_child(run_pid);
    // Bounded like the probe drain: a grandchild holding a pipe
    // open must not wedge playback after the script ended (the
    // non-zero arm drains both pipes, so up to ~4 s). The finished
    // arms poll stop during that bound: pressing stop while a
    // grandchild holds a pipe abandons the drain promptly and
    // reports Stopped instead of holding playback finish (or a
    // crash dialog) hostage to the grandchild. The already-stopped
    // arm keeps its plain brief wait — the tree was just killed, so
    // EOF is imminent, and the tail is worth collecting for the log.
    let drain_tail = |rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>, wait: Duration| {
        rx.and_then(|rx| recv_drain(&rx, wait, is_stopped))
    };
    match run_outcome {
        WaitOutcome::Stopped | WaitOutcome::TimedOut => {
            // TimedOut is unreachable: no timeout set on the run phase.
            let tail = stdout_rx
                .and_then(|rx| rx.recv_timeout(Duration::from_millis(500)).ok())
                .unwrap_or_default();
            log_stdout_tail(&tail);
            RunCSharpOutcome::Stopped
        }
        WaitOutcome::Finished(status) if status.success() => {
            match drain_tail(stdout_rx, Duration::from_secs(2)) {
                Some(tail) => {
                    log_stdout_tail(&tail);
                    RunCSharpOutcome::Executed
                }
                None if is_stopped() => RunCSharpOutcome::Stopped,
                // Bound expired with a grandchild still holding the
                // pipe: the script itself succeeded.
                None => RunCSharpOutcome::Executed,
            }
        }
        WaitOutcome::Finished(status) => {
            let stdout_tail = match drain_tail(stdout_rx, Duration::from_secs(2)) {
                Some(tail) => tail,
                None if is_stopped() => return RunCSharpOutcome::Stopped,
                None => Vec::new(),
            };
            log_stdout_tail(&stdout_tail);
            let stderr_tail = match drain_tail(stderr_rx, Duration::from_secs(2)) {
                Some(tail) => tail,
                None if is_stopped() => return RunCSharpOutcome::Stopped,
                None => Vec::new(),
            };
            let mut detail = crash_detail(&String::from_utf8_lossy(&stderr_tail));
            if detail.is_empty() {
                // The script printed its diagnostics to stdout and
                // died without a stderr report — surface that
                // instead of a bare exit code.
                detail = crash_detail(&String::from_utf8_lossy(&stdout_tail));
            }
            RunCSharpOutcome::NonZeroExit(status.code().unwrap_or(-1), detail)
        }
    }
}

/// Best-effort temp-dir removal on drop (a crashed build must not litter
/// `%TEMP%` with a project per `RUN CSHARP`).
struct TempDirGuard {
    dir: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        // A script can leave a huge or very deep tree in its
        // throwaway project; deleting that inline would block
        // playback finishing/stopping for as long as the tree
        // takes to unlink. Only a tree inside the synchronous
        // budget is removed here — and by a bounded sweep, so a
        // tree still growing under a daemonised grandchild
        // cannot stretch the attempt either. Over-budget trees
        // go straight to the detached sweep below.
        let within_budget = temp_tree_within_budget(
            &self.dir,
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            TEMP_CLEANUP_SYNC_MAX_DEPTH,
        );
        if within_budget {
            // Short bounded retry first: the just-finished or
            // just-killed `dotnet` child may still be releasing
            // file locks (Windows DLLs, antivirus, a grandchild's
            // last write), and a single attempt left the project
            // — script source included — behind in the temp
            // directory. The worst case adds ~230 ms of sleeps to
            // playback finishing/stopping, only when removal is
            // actually failing.
            let gone = remove_dir_all_with_retry(
                &self.dir,
                6,
                Duration::from_millis(10),
                Duration::from_millis(80),
                TEMP_CLEANUP_SYNC_MAX_ENTRIES,
                &mut |path| remove_temp_tree_bounded_result(path),
                &mut std::thread::sleep,
            );
            if gone {
                return;
            }
        }
        // Still locked (a daemonised grandchild or a scanner
        // holding a file), or over the synchronous budget: keep
        // retrying on a detached thread rather than holding
        // playback hostage or giving up at once. The directory
        // name is unique per run, so a late removal cannot touch
        // a later run's project; if the process exits first, the
        // thread dies with it and the directory is left as
        // before. An over-budget tree gets fewer attempts: each
        // failed attempt re-walks the whole tree, so the locked
        // small-tree schedule would multiply that I/O.
        let attempts = if within_budget { 40 } else { 4 };
        let dir = self.dir.clone();
        let _ = std::thread::Builder::new()
            .name("csharp-temp-cleanup".to_string())
            .spawn(move || {
                remove_dir_all_with_retry(
                    &dir,
                    attempts,
                    Duration::from_millis(250),
                    Duration::from_millis(250),
                    TEMP_CLEANUP_DETACHED_CLEAR_MAX_ENTRIES,
                    &mut |path| remove_temp_dir_path(path),
                    &mut std::thread::sleep,
                );
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises the env-mutating tests in this module (env vars are
    /// process-global; see `type_date_env.rs` for the same pattern).
    #[cfg_attr(windows, allow(dead_code))]
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// RAII guard: sets an env var for the test, restores the old value
    /// (or unsets it) on drop.
    #[cfg_attr(windows, allow(dead_code))]
    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvGuard {
        #[cfg_attr(windows, allow(dead_code))]
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            EnvGuard { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn stdout_log_message_only_when_not_a_terminal() {
        // Terminal: the tee already showed it live — no double print.
        assert_eq!(stdout_log_message(b"hello\n", true), None);
        // GUI / redirected stdout: captured output reaches the log.
        assert_eq!(
            stdout_log_message(b"hello\n", false).as_deref(),
            Some("openrecorder: RUN CSHARP stdout:\nhello")
        );
        // Nothing printed: nothing logged.
        assert_eq!(stdout_log_message(b"", false), None);
        assert_eq!(stdout_log_message(b"  \n", false), None);
        // A spewing script cannot flood the log: bounded tail kept.
        let spew = vec![b'y'; 64 * 1024];
        let msg = stdout_log_message(&spew, false).unwrap();
        assert!(
            msg.len() < 8 * 1024 + 64,
            "log message unbounded: {}",
            msg.len()
        );
    }

    #[test]
    fn crash_detail_never_splits_grapheme_cluster() {
        // The 1000-byte cap must back off to a grapheme boundary:
        // a cluster straddling the cut drops whole instead of
        // leaving half of it at the end of the detail.
        // Combining sequence: base ends at byte 1000, mark past it.
        let s = format!("{}e\u{301}{}", "a".repeat(999), "b".repeat(10));
        assert_eq!(crash_detail(&s), "a".repeat(999));
        // Regional-indicator pair: first indicator ends at 1000.
        let s = format!("{}\u{1f1fb}\u{1f1f3}{}", "a".repeat(996), "b".repeat(10));
        assert_eq!(crash_detail(&s), "a".repeat(996));
        // ZWJ sequence: the cut would land right after the joiner.
        let s = format!(
            "{}\u{1f468}\u{200d}\u{1f469}{}",
            "a".repeat(993),
            "b".repeat(10)
        );
        assert_eq!(crash_detail(&s), "a".repeat(993));
        // Flag tag sequence: the cut would keep the base plus one
        // invisible tag char and drop the rest.
        let s = format!(
            "{}\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}{}",
            "a".repeat(992),
            "b".repeat(10)
        );
        assert_eq!(crash_detail(&s), "a".repeat(992));
        // A cluster ending exactly at the cap is kept whole, and
        // plain text keeps the exact 1000-byte head.
        let s = format!("{}e\u{301}{}", "a".repeat(997), "b".repeat(10));
        assert_eq!(crash_detail(&s), format!("{}e\u{301}", "a".repeat(997)));
        assert_eq!(crash_detail(&"a".repeat(1500)), "a".repeat(1000));
        // Line selection is unchanged: start at the unhandled-
        // exception line, at most six lines.
        let s = "own log\nUnhandled exception. boom\n  at X()\n".to_string() + &"tail\n".repeat(10);
        assert_eq!(
            crash_detail(&s),
            "Unhandled exception. boom\n  at X()\ntail\ntail\ntail\ntail"
        );
    }

    #[test]
    fn parse_runtime_line_reads_framework_and_version() {
        let r = parse_runtime_line(
            "Microsoft.NETCore.App 8.0.11 [/usr/share/dotnet/shared/Microsoft.NETCore.App]",
        )
        .unwrap();
        assert_eq!(
            r,
            Runtime {
                framework: "Microsoft.NETCore.App".to_string(),
                major: 8,
                minor: 0,
            }
        );
        assert!(parse_runtime_line("garbage").is_none());
        assert!(parse_runtime_line("Microsoft.NETCore.App x.y.z").is_none());
    }

    #[test]
    fn select_target_framework_prefers_windowsdesktop() {
        let runtimes = vec![
            Runtime {
                framework: "Microsoft.NETCore.App".to_string(),
                major: 9,
                minor: 0,
            },
            Runtime {
                framework: "Microsoft.WindowsDesktop.App".to_string(),
                major: 8,
                minor: 0,
            },
        ];
        assert_eq!(
            select_target_framework(&runtimes, &[(9, 0)]),
            Some(("net8.0-windows".to_string(), true, false))
        );
        assert_eq!(
            select_target_framework(&runtimes[..1], &[(9, 0)]),
            Some(("net9.0".to_string(), false, false))
        );
        // SDK older than the runtime caps the target and needs
        // roll-forward to run on the newer runtime.
        assert_eq!(
            select_target_framework(&runtimes[..1], &[(8, 0)]),
            Some(("net8.0".to_string(), false, true))
        );
        // SDK newer than the runtime does not raise the target:
        // nothing installed could run it.
        assert_eq!(
            select_target_framework(&runtimes[..1], &[(10, 0)]),
            Some(("net9.0".to_string(), false, false))
        );
        assert_eq!(select_target_framework(&[], &[(8, 0)]), None);
    }

    #[test]
    fn descendants_from_pairs_walks_the_whole_tree_only() {
        // root 10 -> 11 -> 12, root 10 -> 13; 99/1 unrelated, and a
        // stale pair naming the root as its own descendant is ignored.
        let pairs = [(11, 10), (12, 11), (13, 10), (99, 1), (10, 11), (14, 99)];
        let mut found = descendants_from_pairs(10, &pairs);
        found.sort_unstable();
        assert_eq!(found, vec![11, 12, 13]);
        assert!(descendants_from_pairs(42, &pairs).is_empty());
    }

    #[test]
    fn parse_stat_ppid_survives_parens_and_spaces_in_comm() {
        // Full post-comm field run: state, ppid, then fields
        // 5..=21, then starttime (field 22).
        let stat =
            "123 (dotnet) S 45 123 123 0 -1 4194560 148 0 0 0 0 0 0 0 20 0 1 0 519580 2772992";
        assert_eq!(parse_stat_ppid(stat), Some(45));
        assert_eq!(parse_stat_ppid_starttime(stat), Some((45, 519580)));
        let weird = "123 (weird ) name) R 7 123 123 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 424242 0";
        assert_eq!(parse_stat_ppid(weird), Some(7));
        assert_eq!(parse_stat_ppid_starttime(weird), Some((7, 424242)));
        assert_eq!(parse_stat_ppid("garbage"), None);
        // Truncated before starttime: no pin, no record.
        assert_eq!(parse_stat_ppid_starttime("123 (dotnet) S 45 123 0"), None);
    }

    #[test]
    fn descendant_polling_is_dense_early_then_steady() {
        // The phase-exit window (daemonise + orphan + phase
        // child exit before any sweep records the daemon) is
        // narrowed by dense sweeping at phase start; after the
        // early window the steady interval bounds sweep cost
        // for the rest of a long phase.
        assert_eq!(
            descendant_poll_interval(Duration::ZERO),
            DESCENDANT_EARLY_POLL_INTERVAL
        );
        assert_eq!(
            descendant_poll_interval(DESCENDANT_EARLY_POLL_WINDOW - Duration::from_millis(1)),
            DESCENDANT_EARLY_POLL_INTERVAL
        );
        assert_eq!(
            descendant_poll_interval(DESCENDANT_EARLY_POLL_WINDOW),
            DESCENDANT_POLL_INTERVAL
        );
        assert_eq!(
            descendant_poll_interval(Duration::from_secs(60)),
            DESCENDANT_POLL_INTERVAL
        );
        assert!(
            DESCENDANT_EARLY_POLL_INTERVAL < DESCENDANT_POLL_INTERVAL,
            "early sweeping must be denser than steady-state"
        );
    }

    #[test]
    fn parse_ps_pairs_reads_pid_ppid_lines() {
        assert_eq!(
            parse_ps_pairs("  10     1\n  11    10\njunk line\n 12 11\n"),
            vec![(10, 1), (11, 10), (12, 11)]
        );
    }

    #[test]
    fn read_ps_pairs_caps_retention_and_drains() {
        // Regression: the macOS kill-time scan used
        // `Command::output()`, retaining all of `ps` stdout
        // (and stderr) plus a lossy-decoded copy before
        // parsing. A process table swollen by the very script
        // being stopped (or a misbehaving `ps`) grew that
        // retention without bound on the stop path. Retention
        // is now capped while draining continues to EOF, so
        // `ps` never blocks on a full pipe; an over-long line
        // is dropped whole rather than parsed truncated into
        // a wrong pid, and lines after it still parse.
        let mut input = Vec::new();
        input.extend_from_slice(b"  10     1\n");
        input.extend_from_slice(&vec![b'x'; 1 << 20]);
        input.extend_from_slice(b"\n  11    10\n  12    11\n  13    12\n");
        let mut cursor = std::io::Cursor::new(input.clone());
        let pairs = read_ps_pairs(&mut cursor, 3);
        assert_eq!(pairs, vec![(10, 1), (11, 10), (12, 11)]);
        assert_eq!(
            cursor.position(),
            input.len() as u64,
            "drain must reach EOF past the retention cap"
        );
        // A final line without a newline still parses.
        let mut cursor = std::io::Cursor::new(b"  10     1\n  11    10".to_vec());
        assert_eq!(read_ps_pairs(&mut cursor, 8), vec![(10, 1), (11, 10)]);
    }

    /// Spawn a fake `ps` (a shell script) with piped stdout, the
    /// shape the macOS kill-time scan collects from.
    #[cfg(unix)]
    fn fake_ps(script: &str) -> Child {
        Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake ps")
    }

    #[cfg(unix)]
    #[test]
    fn ps_scan_hung_with_stdout_open_times_out_to_empty() {
        // Regression: the macOS kill-time `ps` scan read stdout
        // to EOF and then waited with no wall-clock bound, so a
        // hung `ps` (holding its stdout open) blocked playback
        // stop indefinitely. The scan must give up at its
        // deadline, kill the child, and degrade to the same
        // empty result a failed scan returns.
        let started = Instant::now();
        let found = collect_ps_descendants(
            fake_ps("printf '  11    10\\n'; exec sleep 30"),
            10,
            Duration::from_millis(300),
        );
        assert!(found.is_empty(), "timed-out scan must degrade: {found:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "hung ps held the scan for {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ps_scan_hung_after_closing_stdout_times_out_to_empty() {
        // Same bound on the wait phase: EOF alone is not exit —
        // a `ps` that closes stdout and then hangs must not
        // block the stop path in `wait()` either.
        let started = Instant::now();
        let found = collect_ps_descendants(
            fake_ps("printf '  11    10\\n'; exec 1>&-; exec sleep 30"),
            10,
            Duration::from_millis(300),
        );
        assert!(found.is_empty(), "timed-out scan must degrade: {found:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "hung ps held the scan for {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ps_scan_success_and_failure_verdicts_preserved() {
        // A prompt, successful scan still yields the descendants;
        // a non-zero exit still discards whatever it printed.
        let found = collect_ps_descendants(
            fake_ps("printf '  11    10\\n  12    11\\n  13     1\\n'"),
            10,
            Duration::from_secs(5),
        );
        assert_eq!(found, vec![11, 12]);
        let found = collect_ps_descendants(
            fake_ps("printf '  11    10\\n'; exit 3"),
            10,
            Duration::from_secs(5),
        );
        assert!(found.is_empty(), "failed ps must degrade: {found:?}");
    }

    #[test]
    fn macos_start_time_packing_pins_the_incarnation() {
        // Distinct start instants pack distinctly, down to the
        // microsecond; the same instant packs identically.
        assert_eq!(
            pack_macos_start_time(1_700_000_000, 123_456),
            Some(1_700_000_000_123_456)
        );
        assert_eq!(
            pack_macos_start_time(1_700_000_000, 123_457),
            Some(1_700_000_000_123_457)
        );
        assert_eq!(pack_macos_start_time(0, 0), Some(0));
        // Out-of-range microseconds would alias the next second,
        // and an overflowing second cannot be a real start time:
        // no pin rather than a colliding one.
        assert_eq!(pack_macos_start_time(1_700_000_000, 1_000_000), None);
        assert_eq!(pack_macos_start_time(u64::MAX, 0), None);
    }

    #[test]
    fn bsdinfo_entry_requires_the_requested_pid() {
        assert_eq!(
            bsdinfo_snapshot_entry(42, 42, 7, 1_700_000_000, 5),
            Some((42, 7, 1_700_000_000_000_005))
        );
        // Record naming a different pid (table changed under the
        // sweep), pid 0, and an un-packable start time all drop.
        assert_eq!(bsdinfo_snapshot_entry(42, 43, 7, 1_700_000_000, 5), None);
        assert_eq!(bsdinfo_snapshot_entry(0, 0, 0, 1_700_000_000, 5), None);
        assert_eq!(
            bsdinfo_snapshot_entry(42, 42, 7, 1_700_000_000, 1_000_000),
            None
        );
    }

    #[test]
    fn descendants_to_record_follows_seeds_past_orphaning() {
        // Root 10 (start 100) -> 11 -> 12; 13 was recorded in an
        // earlier sweep, then orphaned (ppid now 1) and forked
        // 14. 99/15 unrelated; 16 is the recorder itself under
        // the root, with its own child 17.
        let snapshot = [
            (10, 1, 100),
            (11, 10, 110),
            (12, 11, 120),
            (13, 1, 130),
            (14, 13, 140),
            (99, 1, 990),
            (15, 99, 150),
            (16, 10, 160),
            (17, 16, 170),
        ];
        let recorded = std::collections::HashMap::from([(13, (130, 0))]);
        let found = descendants_to_record(10, Some(100), &recorded, &snapshot, 16);
        // Parents before children; the orphaned seed's child is
        // found; unrelated and the recorder's subtree are not.
        assert_eq!(found, vec![(11, 110), (14, 140), (12, 120)]);
    }

    #[test]
    fn descendants_to_record_never_seeds_from_a_reused_pid() {
        // Root pid reused (start 200, not the pinned 100): its
        // children are an unrelated subtree and must not be
        // adopted. Same for a recorded seed whose pid was reused.
        let snapshot = [(10, 1, 200), (11, 10, 110), (13, 1, 300), (14, 13, 140)];
        let recorded = std::collections::HashMap::from([(13, (130, 0))]);
        assert!(descendants_to_record(10, Some(100), &recorded, &snapshot, 16).is_empty());
        // No root pin at all (root already gone at spawn): the
        // root is not a seed either.
        assert!(descendants_to_record(10, None, &recorded, &snapshot, 16).is_empty());
    }

    #[test]
    fn merge_recorded_repins_reuse_and_prunes_at_the_cap() {
        let present: std::collections::HashSet<u32> = [11, 12].into_iter().collect();
        let mut recorded = RecordedDescendants::default();
        merge_recorded(&mut recorded, vec![(11, 110), (12, 120)], &present);
        assert_eq!(recorded.map[&11], (110, 0));
        assert_eq!(recorded.map[&12], (120, 1));
        // Same incarnation again: sequence (kill order) is kept.
        merge_recorded(&mut recorded, vec![(11, 110)], &present);
        assert_eq!(recorded.map[&11], (110, 0));
        // Same pid, new incarnation, genuinely a descendant
        // again: re-pinned with a fresh sequence.
        merge_recorded(&mut recorded, vec![(11, 210)], &present);
        assert_eq!(recorded.map[&11], (210, 2));

        // At the cap, absent (dead) entries are pruned to make
        // room; a record full of live processes skips new finds.
        let mut full = RecordedDescendants::default();
        for pid in 0..MAX_TRACKED_DESCENDANTS as u32 {
            full.map.insert(10_000 + pid, (1, u64::from(pid)));
        }
        full.next_seq = MAX_TRACKED_DESCENDANTS as u64;
        let live: std::collections::HashSet<u32> = full.map.keys().copied().collect();
        merge_recorded(&mut full, vec![(42, 420)], &live);
        assert!(!full.map.contains_key(&42), "live-full record grew");
        let mut mostly_dead = live.clone();
        mostly_dead.remove(&10_000);
        merge_recorded(&mut full, vec![(42, 420)], &mostly_dead);
        assert_eq!(full.map[&42].0, 420);
        assert!(!full.map.contains_key(&10_000), "dead entry not pruned");
    }

    #[test]
    fn parse_compile_errors_extracts_line_and_message() {
        let out = "  Program.cs(3,5): error CS1002: ; expected\n\
                   Program.cs(7,1): error CS1513: } expected\n\
                   Build FAILED.\n";
        assert_eq!(
            parse_compile_errors(out),
            vec![
                "Line 3: ; expected".to_string(),
                "Line 7: } expected".to_string(),
            ]
        );
        assert!(parse_compile_errors("Build succeeded.\n").is_empty());
    }

    #[test]
    fn parse_compile_errors_dedupes_and_strips_project_suffix() {
        // Real `dotnet build -v q` prints each diagnostic once inline and
        // again in the failure summary, with a trailing ` [<project>]`
        // suffix — the user must see each error once, without the
        // throwaway temp-project path.
        let out = "  /tmp/x/Program.cs(3,5): error CS1002: ; expected [/tmp/x/run.csproj]\n\
                   Build FAILED.\n\
                   /tmp/x/Program.cs(3,5): error CS1002: ; expected [/tmp/x/run.csproj]\n\
                       0 Warning(s)\n\
                       1 Error(s)\n";
        assert_eq!(
            parse_compile_errors(out),
            vec!["Line 3: ; expected".to_string()]
        );
    }

    #[test]
    fn parse_compile_errors_ignores_error_substring_in_paths() {
        // A log line that merely mentions a path containing the
        // substring "error" (a user named `terror`, a folder called
        // `error-logs`) is not a diagnostic and must not be shown to
        // the user as a compile error.
        let out = "  Restored /home/terror/run.csproj (in 120 ms).\n\
                   Program.cs(3,5): error CS1002: ; expected\n\
                   Build FAILED.\n";
        assert_eq!(
            parse_compile_errors(out),
            vec!["Line 3: ; expected".to_string()]
        );
        // Location-less MSBuild diagnostics are still reported.
        let out = "error NETSDK1045: The current .NET SDK does not support targeting .NET 9.0.\n";
        assert_eq!(parse_compile_errors(out).len(), 1);
    }

    #[test]
    fn lossy_build_output_survives_non_utf8_bytes() {
        // One legacy-code-page byte in the output (localised SDK,
        // temp path) must not discard the diagnostics around it.
        let output = lossy_build_output(b"Program.cs(3,5): error CS1002: ; expected \xff\xfe\n");
        assert_eq!(parse_compile_errors(&output).len(), 1);
        assert!(parse_compile_errors(&output)[0].starts_with("Line 3:"));
    }

    #[test]
    fn capped_drain_keeps_head_and_tail_within_cap() {
        // Within the cap the bytes come back exact; past it the
        // head and the tail survive (probe lists at the start,
        // build diagnostics at the end) and the result never
        // exceeds the cap.
        let small = spawn_capped_drain(std::io::Cursor::new(b"abc\ndef\n".to_vec()), 64)
            .recv()
            .unwrap();
        assert_eq!(small, b"abc\ndef\n");
        let mut big = b"HEAD-LINE\n".to_vec();
        big.extend(std::iter::repeat_n(b'x', 4096));
        big.extend_from_slice(b"\nTAIL-LINE\n");
        let kept = spawn_capped_drain(std::io::Cursor::new(big), 256)
            .recv()
            .unwrap();
        assert!(kept.len() <= 256, "kept {} bytes over cap", kept.len());
        let text = String::from_utf8_lossy(&kept);
        assert!(text.starts_with("HEAD-LINE\n"), "head lost: {text:?}");
        assert!(text.ends_with("TAIL-LINE\n"), "tail lost: {text:?}");
    }

    #[cfg(unix)]
    #[test]
    fn fresh_temp_dir_is_private_to_the_user() {
        // The temp project holds the user's script source; on a
        // shared machine a world-readable /tmp directory lets every
        // other local user read it while it builds and runs.
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_temp_dir().expect("temp dir");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o700, "temp dir mode {mode:o} is not private");
    }

    /// Child half of
    /// [`fresh_temp_dir_survives_extreme_umask`]: runs only when
    /// the parent test re-execs this binary with the umask in
    /// the environment (umask is process-wide, so setting it
    /// in-process would race the parallel tests). Without the
    /// environment it is a no-op. Prints the created directory
    /// so the parent can check its mode and clean it up.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_temp_dir_child() {
        let Ok(mask) = std::env::var("OMR_CSHARP_EXTREME_UMASK_MASK") else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        let dir = fresh_temp_dir().expect("temp dir");
        write_throwaway_project(&dir, "class Program {}", "net8.0", false, Some("8.0.404"))
            .expect("write throwaway project");
        crate::out_line!("OMR_CSHARP_TEMP_DIR={}", dir.display());
    }

    /// `mkdir`'s mode is masked by the process umask, so under
    /// an extreme umask (`0777`, or `0277` stripping owner
    /// write) the throwaway project dir was minted `0000`/`0500`
    /// despite the requested `0700` — the project write then
    /// failed with EACCES and every `RUN CSHARP` errored before
    /// `dotnet` even started. A directory this call just
    /// created must land exactly `0700` (healed, never widened
    /// past owner), like the config-dir ensure.
    #[cfg(unix)]
    #[test]
    fn fresh_temp_dir_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        for mask in [0o777u32, 0o277] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "csharp_runner::tests::extreme_umask_temp_dir_child",
                    "--nocapture",
                ])
                .env("OMR_CSHARP_EXTREME_UMASK_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let dir = stdout
                .lines()
                .find_map(|line| line.strip_prefix("OMR_CSHARP_TEMP_DIR="))
                .map(PathBuf::from);
            let mode = dir
                .as_ref()
                .map(|dir| std::fs::symlink_metadata(dir).unwrap().permissions().mode() & 0o777);
            let project_written = dir
                .as_ref()
                .is_some_and(|dir| dir.join("Program.cs").exists());
            // The files inside are healed too: plain `fs::write`
            // mints them `0666 & ~umask` — `0000` under `0777`,
            // so `dotnet` could not even read the project it was
            // asked to build, and `0400` under `0277`. They must
            // land owner-readable/writable and never group/other
            // (the script source is private), i.e. exactly `0600`.
            let file_modes: Vec<(&str, Option<u32>)> = [
                "Program.cs",
                "run.csproj",
                "Directory.Build.props",
                "Directory.Build.targets",
                "Directory.Packages.props",
                ".editorconfig",
                "nuget.config",
                "global.json",
            ]
            .iter()
            .map(|name| {
                (
                    *name,
                    dir.as_ref().and_then(|dir| {
                        std::fs::symlink_metadata(dir.join(name))
                            .ok()
                            .map(|meta| meta.permissions().mode() & 0o777)
                    }),
                )
            })
            .collect();
            if let Some(dir) = &dir {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                let _ = std::fs::remove_dir_all(dir);
            }
            assert!(
                output.status.success(),
                "temp project under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(mode, Some(0o700), "temp dir under umask {mask:o}");
            assert!(project_written, "project missing under umask {mask:o}");
            for (name, file_mode) in file_modes {
                assert_eq!(
                    file_mode,
                    Some(0o600),
                    "{name} under umask {mask:o} is not owner-only readable/writable"
                );
            }
        }
    }

    #[test]
    fn parse_sdk_line_reads_version_and_pin_token() {
        assert_eq!(
            parse_sdk_line("8.0.404 [/usr/share/dotnet/sdk]"),
            Some(((8, 0, 404), Some("8.0.404".to_string())))
        );
        assert_eq!(
            parse_sdk_line("9.0.100-preview.7.24407.12 [/fake/sdk]"),
            Some(((9, 0, 100), Some("9.0.100-preview.7.24407.12".to_string())))
        );
        // A token that could break out of the `global.json` string
        // still counts as an SDK, but is never pinned.
        assert_eq!(
            parse_sdk_line("8.0.404-foo\"bar [/fake/sdk]"),
            Some(((8, 0, 404), None))
        );
        assert!(parse_sdk_line("garbage").is_none());
    }

    #[test]
    fn env_rooted_candidate_ignores_relative_home() {
        use std::ffi::OsString;
        assert_eq!(
            env_rooted_candidate(Some(OsString::from("/home/tester")), &[".dotnet", "dotnet"]),
            Some(PathBuf::from("/home/tester/.dotnet/dotnet"))
        );
        // Relative/empty HOME counts as missing: the candidate
        // must never name an executable under the launch (or
        // throwaway-project) directory.
        for rel in ["home/tester", ".", ""] {
            assert_eq!(
                env_rooted_candidate(Some(OsString::from(rel)), &[".dotnet", "dotnet"]),
                None,
                "{rel:?}"
            );
        }
        assert_eq!(env_rooted_candidate(None, &["dotnet"]), None);
    }

    #[test]
    fn resolve_dotnet_exe_searches_path_then_standard_locations() {
        // A GUI launched from the desktop does not inherit the
        // shell PATH (macOS SDK installs live in
        // /usr/local/share/dotnet, known only to shell profiles),
        // so a bare "dotnet" reported a missing SDK where one is
        // installed. Resolution must search PATH, then the
        // standard locations, and pin an absolute path so the
        // build phase (working directory = throwaway project)
        // cannot reinterpret a relative entry.
        let cwd = PathBuf::from("/work");
        let exe_name = if cfg!(windows) {
            "dotnet.exe"
        } else {
            "dotnet"
        };
        let in_path = PathBuf::from("/opt/tools").join(exe_name);
        let standard = PathBuf::from("/usr/local/share/dotnet").join(exe_name);
        let candidates = vec![standard.clone()];
        let path_var = std::env::join_paths(["/opt/tools", "/usr/bin"]).unwrap();

        // PATH wins over the standard locations.
        let found = resolve_dotnet_exe(None, Some(&path_var), &candidates, &cwd, &|p: &Path| {
            p == in_path || p == standard
        });
        assert_eq!(found, in_path.to_string_lossy());

        // No usable PATH entry (the GUI-launch case): the
        // standard location is used instead of giving up.
        let found = resolve_dotnet_exe(None, Some(&path_var), &candidates, &cwd, &|p: &Path| {
            p == standard
        });
        assert_eq!(found, standard.to_string_lossy());

        // Nothing anywhere: the bare name, so spawn reports the
        // usual missing-SDK outcome.
        let found = resolve_dotnet_exe(None, Some(&path_var), &candidates, &cwd, &|_: &Path| false);
        assert_eq!(found, "dotnet");

        // An empty override is a configuration slip, not a
        // request to spawn nothing.
        let found = resolve_dotnet_exe(
            Some("  "),
            Some(&path_var),
            &candidates,
            &cwd,
            &|p: &Path| p == in_path,
        );
        assert_eq!(found, in_path.to_string_lossy());

        // A relative override path is pinned against the
        // recorder's working directory, not the throwaway
        // project's (where the build child runs).
        let found = resolve_dotnet_exe(
            Some("tools/dotnet"),
            Some(&path_var),
            &candidates,
            &cwd,
            &|_: &Path| false,
        );
        assert_eq!(found, cwd.join("tools").join("dotnet").to_string_lossy());

        // A relative PATH entry is pinned the same way, and a
        // non-executable namesake earlier on PATH does not stop
        // the search.
        let relative_path = std::env::join_paths(["bin", "/opt/tools"]).unwrap();
        let found = resolve_dotnet_exe(
            None,
            Some(&relative_path),
            &candidates,
            &cwd,
            &|p: &Path| p == in_path,
        );
        assert_eq!(found, in_path.to_string_lossy());
        let in_relative = cwd.join("bin").join(exe_name);
        let found = resolve_dotnet_exe(
            None,
            Some(&relative_path),
            &candidates,
            &cwd,
            &|p: &Path| p == in_relative,
        );
        assert_eq!(found, in_relative.to_string_lossy());

        // A bare-name override never falls back to the standard
        // locations: the user asked for that executable.
        let found = resolve_dotnet_exe(
            Some("dotnet-custom"),
            Some(&path_var),
            &candidates,
            &cwd,
            &|p: &Path| p == standard,
        );
        assert_eq!(found, "dotnet-custom");
    }

    #[test]
    fn dotnet_path_search_is_bounded() {
        // Regression: `search_path` stat'ed every `PATH` entry
        // without bound, so a huge or duplicate-flooded `PATH`
        // stalled every `RUN CSHARP` probing dir after dir. The
        // honoured entries are capped like the OPEN FILE search
        // (256 unique dirs probed, 4096 entries scanned): a
        // `dotnet` only reachable past the caps reads as not
        // found, the same verdict as it being absent, while
        // normal values keep first-match order, duplicates do
        // not consume the unique budget, and empty/relative
        // entries keep their meaning.
        use std::cell::Cell;
        let cwd = PathBuf::from("/work");
        let exe_name = if cfg!(windows) {
            "dotnet.exe"
        } else {
            "dotnet"
        };
        let in_path = PathBuf::from("/opt/tools").join(exe_name);
        let resolve_counting = |entries: &[String]| {
            let probes = Cell::new(0usize);
            let path_var = std::env::join_paths(entries.iter()).unwrap();
            let found = resolve_dotnet_exe(None, Some(&path_var), &[], &cwd, &|p: &Path| {
                probes.set(probes.get() + 1);
                p == in_path
            });
            (found, probes.get())
        };

        // Past the unique-dir cap the executable is not found
        // and probing stops at the cap.
        let mut entries: Vec<String> = (0..PATH_SEARCH_MAX_DIRS + 44)
            .map(|i| format!("/nonexistent-omr-{i}"))
            .collect();
        entries.push("/opt/tools".to_string());
        let (found, probes) = resolve_counting(&entries);
        assert_eq!(found, "dotnet", "unique-dir cap not honoured");
        assert_eq!(
            probes, PATH_SEARCH_MAX_DIRS,
            "probed past the unique-dir cap"
        );

        // A duplicate flood cannot consume the scan either: the
        // real dir after thousands of repeats is past the
        // scanned-entries bound, and the repeats are probed
        // only once.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); PATH_SEARCH_MAX_ENTRIES + 904];
        entries.push("/opt/tools".to_string());
        let (found, probes) = resolve_counting(&entries);
        assert_eq!(found, "dotnet", "duplicate flood not bounded");
        assert_eq!(probes, 1, "duplicate entries re-probed");

        // Duplicates within the scanned bound do not consume
        // the unique budget, and a normal search still resolves.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); PATH_SEARCH_MAX_DIRS + 44];
        entries.push("/opt/tools".to_string());
        let (found, probes) = resolve_counting(&entries);
        assert_eq!(found, in_path.to_string_lossy());
        assert_eq!(probes, 2, "duplicate entries re-probed");

        // Empty and relative entries keep their `PATH` meaning
        // and order (empty is the cwd, relative is pinned
        // against it); only exact duplicates are dropped, so
        // each is probed once before the match.
        let entries: Vec<String> = ["", "", "bin", "bin", "/opt/tools"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (found, probes) = resolve_counting(&entries);
        assert_eq!(found, in_path.to_string_lossy());
        assert_eq!(probes, 3, "empty/relative duplicates re-probed");
    }

    #[test]
    fn throwaway_project_stops_parent_folder_build_customisation() {
        // MSBuild/host folder searches walk up from the project
        // folder — through the shared temp directory and beyond —
        // so the project must carry its own stop-search files and
        // SDK pin, or a parent folder's build files decide how
        // the script compiles (or run build logic of their own).
        let dir = fresh_temp_dir().expect("temp dir");
        write_throwaway_project(&dir, "class Program {}", "net8.0", false, Some("8.0.404"))
            .expect("write project");
        for name in [
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
        ] {
            let content = std::fs::read_to_string(dir.join(name))
                .unwrap_or_else(|e| panic!("{name} missing: {e}"));
            assert!(
                content.contains("<Project>") && !content.contains("Import"),
                "{name} is not an empty stop-search file: {content}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join(".editorconfig")).unwrap(),
            "root = true\n"
        );
        let global = std::fs::read_to_string(dir.join("global.json")).unwrap();
        assert!(
            global.contains("\"version\": \"8.0.404\""),
            "SDK not pinned: {global}"
        );
        // NuGet's upward `nuget.config` search must be closed the
        // same way: inherited package sources and fallback folders
        // cleared, package cache pinned inside the project. The
        // source mapping re-added after the clear covers only the
        // known targeting packs, which is safe only while the
        // project declares no package references of its own —
        // pin that too.
        let nuget = std::fs::read_to_string(dir.join("nuget.config"))
            .unwrap_or_else(|e| panic!("nuget.config missing: {e}"));
        for needle in [
            "<packageSources>",
            "<fallbackPackageFolders>",
            // Audit sources are a separate section: clearing
            // package sources alone left a parent/profile audit
            // source in force, and restore's vulnerability audit
            // would still contact it over the network for a
            // script that needs no packages at all.
            "<auditSources>",
            // Inherited source mapping names sources the clear
            // above removed; restore validation/matching against
            // it can fail a build that fetches nothing.
            "<packageSourceMapping>",
            "globalPackagesFolder",
            ".nuget-packages",
            // A parent/profile config disabling automatic restore
            // must not leave the throwaway project unrestored.
            "<add key=\"enabled\" value=\"True\" />",
            "<add key=\"automatic\" value=\"True\" />",
        ] {
            assert!(
                nuget.contains(needle),
                "nuget.config lacks {needle}: {nuget}"
            );
        }
        assert_eq!(
            nuget.matches("<clear />").count(),
            4,
            "inherited sources/fallback/audit/mapping not all cleared: {nuget}"
        );
        let project = std::fs::read_to_string(dir.join("run.csproj")).unwrap();
        assert!(
            !project.contains("PackageReference"),
            "project gained a package reference; the mapped \
             restore sources would not cover it: {project}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn throwaway_project_restore_can_fetch_missing_targeting_pack() {
        // The selected target can be older than the SDK: a newer
        // SDK with only an older WindowsDesktop runtime installed
        // targets that runtime's version (see
        // `select_target_framework_prefers_windowsdesktop`), and
        // the SDK bundles reference/host packs only for its own
        // version. Stock `dotnet build` downloads the older
        // targeting packs during restore; with every source
        // cleared and the package cache redirected into the empty
        // throwaway folder, restore instead failed NU1101 and
        // every RUN CSHARP died as a bogus compile error. The
        // generated config must keep inherited sources cleared
        // but re-add the one stock source, mapped to just the
        // known framework/host pack ids restore may request for
        // this package-reference-free project.
        let dir = fresh_temp_dir().expect("temp dir");
        write_throwaway_project(
            &dir,
            "class Program {}",
            "net8.0-windows",
            true,
            Some("9.0.100"),
        )
        .expect("write project");
        let nuget = std::fs::read_to_string(dir.join("nuget.config"))
            .unwrap_or_else(|e| panic!("nuget.config missing: {e}"));
        for needle in [
            "<add key=\"nuget.org\" value=\"https://api.nuget.org/v3/index.json\" />",
            "<packageSource key=\"nuget.org\">",
            "<package pattern=\"Microsoft.NETCore.App.Ref\" />",
            "<package pattern=\"Microsoft.WindowsDesktop.App.Ref\" />",
            "<package pattern=\"Microsoft.NETCore.App.Host.*\" />",
        ] {
            assert!(
                nuget.contains(needle),
                "nuget.config lacks {needle}: {nuget}"
            );
        }
        // Inherited configuration stays cleared: the stock source
        // above is the only one, added after the clear.
        assert_eq!(
            nuget.matches("<clear />").count(),
            4,
            "inherited sources/fallback/audit/mapping not all cleared: {nuget}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_dir_removal_retries_with_bounded_backoff() {
        // A just-killed `dotnet` child can hold temp-project files
        // locked briefly (Windows DLLs, antivirus, a grandchild's
        // last write); single-attempt removal left the project —
        // script source included — behind. Removal must retry
        // with short backoff, stop as soon as it succeeds, and
        // give up after a bounded number of attempts so playback
        // stop is never held hostage.
        let dir = fresh_temp_dir().expect("temp dir");
        std::fs::write(dir.join("run.dll"), "x").unwrap();

        // Fails twice (locked), then succeeds.
        let mut calls = 0;
        let mut sleeps = Vec::new();
        let gone = remove_dir_all_with_retry(
            &dir,
            6,
            Duration::from_millis(10),
            Duration::from_millis(80),
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            &mut |path| {
                calls += 1;
                if calls < 3 {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                } else {
                    std::fs::remove_dir_all(path)
                }
            },
            &mut |delay| sleeps.push(delay),
        );
        assert!(
            gone && !dir.exists(),
            "locked-then-released dir not removed"
        );
        assert_eq!(calls, 3);
        assert_eq!(
            sleeps,
            [Duration::from_millis(10), Duration::from_millis(20)],
            "backoff must double from the initial delay"
        );

        // Never succeeds: bounded attempts, capped backoff, and
        // no sleep after the final attempt.
        let dir = fresh_temp_dir().expect("temp dir");
        let mut calls = 0;
        let mut sleeps = Vec::new();
        let gone = remove_dir_all_with_retry(
            &dir,
            5,
            Duration::from_millis(10),
            Duration::from_millis(25),
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            &mut |_| {
                calls += 1;
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            },
            &mut |delay| sleeps.push(delay),
        );
        assert!(
            !gone && dir.exists(),
            "permanently locked dir reported gone"
        );
        assert_eq!(calls, 5, "attempts must be bounded");
        assert_eq!(
            sleeps,
            [
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(25),
                Duration::from_millis(25),
            ],
            "backoff must cap at the maximum delay"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Already gone (interrupt cleanup raced us): success
        // without retrying.
        let missing = fresh_temp_dir().expect("temp dir");
        std::fs::remove_dir_all(&missing).unwrap();
        let mut sleeps = Vec::new();
        let gone = remove_dir_all_with_retry(
            &missing,
            6,
            Duration::from_millis(10),
            Duration::from_millis(80),
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            &mut |path| std::fs::remove_dir_all(path),
            &mut |delay| sleeps.push(delay),
        );
        assert!(gone, "already-removed dir must count as gone");
        assert!(sleeps.is_empty(), "already-removed dir retried: {sleeps:?}");
    }

    #[test]
    fn temp_dir_removal_clears_readonly_files_between_retries() {
        // The package cache lives inside the throwaway project
        // now, and extracted package files are read-only — on
        // Windows deleting a read-only file fails outright, so
        // every retry failed the same way and the project (script
        // source included) was left behind permanently. Removal
        // must clear the read-only flag through the tree between
        // attempts. The injected remover simulates the Windows
        // refusal so this is testable on any platform (and as
        // root, where permission bits do not block deletion).
        let dir = fresh_temp_dir().expect("temp dir");
        let nested = dir.join(".nuget-packages").join("pkg").join("1.0.0");
        std::fs::create_dir_all(&nested).unwrap();
        let locked = nested.join("pkg.dll");
        std::fs::write(&locked, "x").unwrap();
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&locked, perms).unwrap();
        assert!(std::fs::metadata(&locked).unwrap().permissions().readonly());

        let mut calls = 0;
        let mut still_readonly_on_retry = true;
        let gone = remove_dir_all_with_retry(
            &dir,
            3,
            Duration::from_millis(1),
            Duration::from_millis(1),
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            &mut |path| {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                } else {
                    still_readonly_on_retry =
                        std::fs::metadata(&locked).unwrap().permissions().readonly();
                    std::fs::remove_dir_all(path)
                }
            },
            &mut |_| {},
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "read-only tree not removed");
        assert!(
            !still_readonly_on_retry,
            "read-only flag not cleared before the retry"
        );
    }

    #[cfg(unix)]
    #[test]
    fn temp_dir_removal_readonly_clear_does_not_follow_symlinks() {
        // Clearing read-only flags must stay inside the throwaway
        // project: a script can leave a symlink to a file outside
        // it, and following the link would chmod a file the
        // cleanup does not own.
        let dir = fresh_temp_dir().expect("temp dir");
        let outside = fresh_temp_dir().expect("temp dir");
        let target = outside.join("keep.txt");
        std::fs::write(&target, "x").unwrap();
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&target, perms).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("link.txt")).unwrap();
        std::fs::write(dir.join("run.dll"), "x").unwrap();

        let mut calls = 0;
        let gone = remove_dir_all_with_retry(
            &dir,
            3,
            Duration::from_millis(1),
            Duration::from_millis(1),
            TEMP_CLEANUP_SYNC_MAX_ENTRIES,
            &mut |path| {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                } else {
                    std::fs::remove_dir_all(path)
                }
            },
            &mut |_| {},
        );
        let target_still_readonly = std::fs::metadata(&target).unwrap().permissions().readonly();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(gone, "project with symlink not removed");
        assert!(
            target_still_readonly,
            "read-only clear followed a symlink out of the project"
        );
    }

    #[test]
    fn temp_tree_budget_bounds_entries_and_depth() {
        // Cleanup runs synchronously on the playback thread (and
        // under the interrupt watchdog), so whether a tree is
        // small enough to delete inline must be decidable with a
        // bounded walk: a script that leaves a huge or very deep
        // tree in its throwaway project must not turn cleanup
        // into an unbounded scan.
        let dir = fresh_temp_dir().expect("temp dir");
        for i in 0..8 {
            std::fs::write(dir.join(format!("f{i}.txt")), "x").unwrap();
        }
        assert!(
            temp_tree_within_budget(&dir, 16, 4),
            "small tree over budget"
        );
        assert!(
            !temp_tree_within_budget(&dir, 4, 4),
            "tree with more entries than the budget reported within it"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Depth alone can exceed the budget even with few entries.
        let dir = fresh_temp_dir().expect("temp dir");
        let mut deep = dir.clone();
        for _ in 0..6 {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("leaf.txt"), "x").unwrap();
        assert!(
            !temp_tree_within_budget(&dir, 64, 3),
            "tree deeper than the budget reported within it"
        );
        assert!(temp_tree_within_budget(&dir, 64, 16));
        let _ = std::fs::remove_dir_all(&dir);

        // Already gone counts as within budget (nothing to do).
        let missing = fresh_temp_dir().expect("temp dir");
        std::fs::remove_dir_all(&missing).unwrap();
        assert!(temp_tree_within_budget(&missing, 1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn temp_tree_budget_and_bounded_removal_do_not_follow_symlinks_or_open_fifos() {
        // A script can leave a symlink to a large tree outside the
        // project and a FIFO inside it. The budget walk must count
        // the link as one leaf (not walk its target), and bounded
        // removal must unlink link and FIFO without following the
        // link or opening the FIFO (opening would block cleanup).
        let dir = fresh_temp_dir().expect("temp dir");
        let outside = fresh_temp_dir().expect("temp dir");
        for i in 0..32 {
            std::fs::write(outside.join(format!("keep{i}.txt")), "x").unwrap();
        }
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        let fifo = dir.join("pipe");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo on a fresh path inside our temp dir.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        std::fs::write(dir.join("run.dll"), "x").unwrap();

        assert!(
            temp_tree_within_budget(&dir, 8, 4),
            "budget walk followed the symlink into the outside tree"
        );
        assert!(
            remove_temp_tree_bounded(&dir, 64),
            "bounded removal did not finish a small tree"
        );
        assert!(!dir.exists(), "project dir left behind");
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            32,
            "bounded removal followed the symlink and deleted outside files"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn bounded_temp_tree_removal_stops_at_budget() {
        // The interrupt path gets one bounded pass over an
        // over-budget tree instead of an unbounded remove_dir_all
        // eating the whole cleanup grace: it must delete at most
        // the budgeted number of entries and report not-gone.
        let dir = fresh_temp_dir().expect("temp dir");
        for i in 0..40 {
            std::fs::write(dir.join(format!("f{i}.txt")), "x").unwrap();
        }
        assert!(
            !remove_temp_tree_bounded(&dir, 10),
            "over-budget tree reported gone after a bounded pass"
        );
        let remaining = std::fs::read_dir(&dir).unwrap().count();
        assert!(
            remaining >= 30,
            "bounded pass deleted past its budget: {remaining} of 40 remain"
        );
        // A later pass with room finishes the job.
        assert!(remove_temp_tree_bounded(&dir, 128));
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn remove_temp_dir_path_unlinks_root_symlink_without_touching_target() {
        // The script runs with the project as its working
        // directory and can replace the project dir itself with a
        // symlink to somewhere else; cleanup must unlink the link,
        // never delete through it.
        let outside = fresh_temp_dir().expect("temp dir");
        std::fs::write(outside.join("keep.txt"), "x").unwrap();
        let link = fresh_temp_dir().expect("temp dir");
        std::fs::remove_dir_all(&link).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        remove_temp_dir_path(&link).expect("unlink root symlink");
        assert!(link.symlink_metadata().is_err(), "link left behind");
        assert!(
            outside.join("keep.txt").exists(),
            "cleanup deleted through the root symlink"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn clear_readonly_recursive_stops_at_entry_budget() {
        // The read-only clear between removal retries walks the
        // tree; on the synchronous path that walk must be bounded
        // like the removal itself, not O(tree) without limit.
        let dir = fresh_temp_dir().expect("temp dir");
        for i in 0..16 {
            let file = dir.join(format!("f{i}.txt"));
            std::fs::write(&file, "x").unwrap();
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&file, perms).unwrap();
        }
        clear_readonly_recursive(&dir, 4);
        let still_readonly = (0..16)
            .filter(|i| {
                std::fs::metadata(dir.join(format!("f{i}.txt")))
                    .unwrap()
                    .permissions()
                    .readonly()
            })
            .count();
        assert!(
            still_readonly >= 12,
            "read-only clear walked past its budget: only {still_readonly} of 16 still read-only"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csproj_plain_and_winforms_shapes() {
        let plain = csproj("net8.0", false);
        assert!(plain.contains("<TargetFramework>net8.0</TargetFramework>"));
        assert!(!plain.contains("UseWindowsForms"));
        let wf = csproj("net9.0-windows", true);
        assert!(wf.contains("<TargetFramework>net9.0-windows</TargetFramework>"));
        assert!(wf.contains("<UseWindowsForms>true</UseWindowsForms>"));
    }

    /// Fake-`dotnet` stub tests — Unix only (the stub is a shell script).
    /// The stub honours `$STUB_MODE`:
    /// - `ok`: lists .NETCore 8.0, build creates both candidate DLLs and
    ///   exits 0, running a DLL appends `ran` to `$STUB_MARKER`.
    /// - `compile-error`: build prints a the specification error, exit 1.
    /// - `windowsdesktop`: lists WindowsDesktop 9.0 (+ .NETCore 9.0).
    /// - `sleep`: like `ok`, but running a DLL sleeps 30s (stop test).
    /// - `probe-spew`: `--list-runtimes` prints the runtime line plus
    ///   1 MiB of junk (far over the ~64 KiB pipe buffer).
    /// - `stdout-spew`: running a DLL prints 256 KiB to stdout.
    /// - `stdout-crash`: running a DLL prints to stdout, exits 3.
    /// - `grandchild`: running a DLL backgrounds `sleep 30`, records
    ///   its pid in `$STUB_MARKER`, and waits (stop tree-kill test).
    /// - `grandchild-daemon` / `build-grandchild-daemon` /
    ///   `probe-grandchild-daemon`: that phase double-forks a
    ///   `sleep 30` (pid in `$STUB_MARKER`) so it is orphaned from
    ///   its intermediate parent, then sleeps in the
    ///   foreground (stop must kill it via the process group).
    /// - `probe-grandchild-setsid` / `build-grandchild-setsid` /
    ///   `grandchild-setsid`: that phase spawns a `setsid sleep 30`
    ///   (pid in `$STUB_MARKER`) under an intermediate that lives
    ///   0.4 s then exits, orphaning it in its own session — past
    ///   the group kill (tracker test; Linux-only here because
    ///   the stub needs a `setsid` utility, which macOS does not
    ///   ship — the macOS tracker path still needs a real-Mac
    ///   run).
    /// - `setsid-detached`: running a DLL spawns the same setsid
    ///   grandchild, then exits 0 normally after 0.6 s (normal
    ///   completion must not kill it).
    /// - `drain-grandchild` / `drain-grandchild-crash`: running a DLL
    ///   backgrounds `sleep 30` (pid in `$STUB_MARKER`, holding both
    ///   pipes) and exits 0 / 134 at once (post-exit drain tests).
    /// - `drain-late-crash`: running a DLL backgrounds a helper that
    ///   writes the unhandled-exception line to stderr after 1 s and
    ///   exits, then exits 3 at once (drain collects late output).
    /// - `probe-drain-grandchild`: `--list-runtimes` backgrounds
    ///   `sleep 30` (pid in `$STUB_MARKER`, holding stdout), prints
    ///   the runtime line, and exits (probe drain test).
    /// - `sdk-older-than-runtime`: runtime 9.0 but only SDK 8.0 —
    ///   building `net9.0` fails NETSDK1045 like a real SDK.
    /// - `no-sdk`: runtime 8.0, no SDK installed at all.
    /// - `build-spew`: build prints one diagnostic, spews 16 MiB,
    ///   records the size of any `build.log` in its cwd in
    ///   `$STUB_MARKER.build`, exits 1.
    /// - `build-spew-before-error`: build spews 5 MiB, then prints
    ///   one diagnostic, exits 1.
    /// - `stdin-check`: probe, build and run each try to read one
    ///   stdin line and record what they got.
    /// - `signal`: running a DLL kills itself with SIGTERM.
    /// Build invocations are recorded in `$STUB_MARKER.build`.
    #[cfg(unix)]
    mod stub_tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

        const STUB: &str = r#"#!/bin/sh
# Fake dotnet for csharp_runner tests. See module docs in tests.
case "$1" in
  --list-sdks)
    case "$STUB_MODE" in
      no-sdk) ;;
      windowsdesktop) echo "9.0.100 [/fake/sdk]" ;;
      *) echo "8.0.404 [/fake/sdk]" ;;
    esac
    ;;
  --list-runtimes)
    case "$STUB_MODE" in
      stdin-check)
        IFS= read -r line || line=""
        echo "probe-stdin=$line" >> "$STUB_MARKER"
        ;;
    esac
    case "$STUB_MODE" in
      probe-sleep)
        sleep 8
        echo "Microsoft.NETCore.App 8.0.0 [/fake/shared/Microsoft.NETCore.App]"
        ;;
      probe-drain-grandchild)
        sleep 30 &
        echo $! >> "$STUB_MARKER"
        ;;
      probe-grandchild-daemon)
        ( sleep 30 & echo $! >> "$STUB_MARKER" )
        sleep 30
        ;;
      probe-grandchild-setsid)
        ( setsid sleep 30 & echo $! >> "$STUB_MARKER"; sleep 0.4 ) &
        sleep 30
        ;;
    esac
    case "$STUB_MODE" in
      windowsdesktop)
        echo "Microsoft.NETCore.App 9.0.0 [/fake/shared/Microsoft.NETCore.App]"
        echo "Microsoft.WindowsDesktop.App 9.0.0 [/fake/shared/Microsoft.WindowsDesktop.App]"
        ;;
      sdk-older-than-runtime)
        echo "Microsoft.NETCore.App 9.0.0 [/fake/shared/Microsoft.NETCore.App]"
        ;;
      *) echo "Microsoft.NETCore.App 8.0.0 [/fake/shared/Microsoft.NETCore.App]" ;;
    esac
    case "$STUB_MODE" in
      probe-spew)
        head -c 1048576 /dev/zero | tr '\0' 'x'
        echo
        ;;
    esac
    ;;
  build)
    tfm=$(sed -n 's/.*<TargetFramework>\([^<]*\)<.*/\1/p' run.csproj)
    echo "build tfm=$tfm args=$* MSBUILDDISABLENODEREUSE=${MSBUILDDISABLENODEREUSE:-} cwd=$(pwd -P)" >> "$STUB_MARKER.build"
    echo "build-umask=$(umask)" >> "$STUB_MARKER.build"
    echo "globaljson=$(tr -d ' \n' < global.json 2>/dev/null) dirprops=$(test -f Directory.Build.props && echo yes) editorconfig=$(tr -d ' \n' < .editorconfig 2>/dev/null)" >> "$STUB_MARKER.build"
    echo "nugetconfig=$(tr -d ' \n' < nuget.config 2>/dev/null) nugetpackages=${NUGET_PACKAGES:-} nugethttpcache=${NUGET_HTTP_CACHE_PATH:-}" >> "$STUB_MARKER.build"
    case "$STUB_MODE" in
      compile-error)
        echo "Program.cs(3,5): error CS1002: ; expected [$PWD/run.csproj]" >&2
        echo "Build FAILED." >&2
        echo "Program.cs(3,5): error CS1002: ; expected [$PWD/run.csproj]" >&2
        exit 1
        ;;
      sdk-older-than-runtime)
        case "$tfm" in
          net9*)
            echo "error NETSDK1045: The current .NET SDK does not support targeting .NET 9.0. [$PWD/run.csproj]" >&2
            exit 1
            ;;
        esac
        ;;
      build-spew)
        echo "Program.cs(3,5): error CS1002: ; expected [$PWD/run.csproj]" >&2
        head -c 16777216 /dev/zero | tr '\0' 'x'
        echo
        size=$(wc -c < build.log 2>/dev/null || echo 0)
        echo "buildlog=$size" >> "$STUB_MARKER.build"
        exit 1
        ;;
      build-spew-before-error)
        head -c 5242880 /dev/zero | tr '\0' 'x'
        echo
        echo "Program.cs(3,5): error CS1002: ; expected [$PWD/run.csproj]"
        exit 1
        ;;
      stdin-check)
        IFS= read -r line || line=""
        echo "build-stdin=$line" >> "$STUB_MARKER.build"
        ;;
      build-grandchild-daemon)
        ( sleep 30 & echo $! >> "$STUB_MARKER" )
        sleep 30
        ;;
      build-grandchild-setsid)
        ( setsid sleep 30 & echo $! >> "$STUB_MARKER"; sleep 0.4 ) &
        sleep 30
        ;;
    esac
    mkdir -p "bin/Release/$tfm"
    touch "bin/Release/$tfm/run.dll"
    ;;
  *.dll)
    case "$STUB_MODE" in
      sleep) sleep 30 ;;
      grandchild)
        sleep 30 &
        echo $! >> "$STUB_MARKER"
        wait
        ;;
      grandchild-daemon)
        ( sleep 30 & echo $! >> "$STUB_MARKER" )
        sleep 30
        ;;
      grandchild-setsid)
        ( setsid sleep 30 & echo $! >> "$STUB_MARKER"; sleep 0.4 ) &
        sleep 30
        ;;
      setsid-detached)
        ( setsid sleep 30 >/dev/null 2>&1 & echo $! >> "$STUB_MARKER"; sleep 0.4 ) >/dev/null 2>&1 &
        sleep 0.6
        ;;
      drain-grandchild)
        sleep 30 &
        echo $! >> "$STUB_MARKER"
        echo "script output"
        ;;
      drain-grandchild-crash)
        sleep 30 &
        echo $! >> "$STUB_MARKER"
        echo "Unhandled exception. System.InvalidOperationException: boom from script" >&2
        exit 134
        ;;
      drain-late-crash)
        ( sleep 1; echo "Unhandled exception. System.InvalidOperationException: late boom" >&2 ) &
        echo $! >> "$STUB_MARKER"
        exit 3
        ;;
      crash)
        echo "Unhandled exception. System.InvalidOperationException: boom from script" >&2
        echo "   at Program.Main() in Program.cs:line 5" >&2
        exit 134
        ;;
      stdout-spew)
        head -c 262144 /dev/zero | tr '\0' 'y'
        echo
        ;;
      stdout-crash)
        echo "printed before crash"
        exit 3
        ;;
      stdin-check)
        IFS= read -r line || line=""
        echo "run-stdin=$line" >> "$STUB_MARKER"
        ;;
      signal) kill -TERM $$ ;;
    esac
    echo "ran $1 rollforward=${DOTNET_ROLL_FORWARD:-} cwd=$(pwd -P) umask=$(umask)" >> "$STUB_MARKER"
    ;;
  *) exit 2 ;;
esac
"#;

        struct StubDotnet {
            dir: PathBuf,
            _lock: std::sync::MutexGuard<'static, ()>,
            _dotnet: EnvGuard,
            _mode: EnvGuard,
            _marker: EnvGuard,
        }

        impl StubDotnet {
            fn new(mode: &str) -> Self {
                let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let dir = fresh_temp_dir().expect("stub temp dir");
                let exe = dir.join("dotnet");
                std::fs::write(&exe, STUB).unwrap();
                std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
                let marker = dir.join("marker");
                let dotnet = EnvGuard::set(DOTNET_ENV_VAR, exe.to_str().unwrap());
                let mode_guard = EnvGuard::set("STUB_MODE", mode);
                let marker_guard = EnvGuard::set("STUB_MARKER", marker.to_str().unwrap());
                StubDotnet {
                    dir,
                    _lock: lock,
                    _dotnet: dotnet,
                    _mode: mode_guard,
                    _marker: marker_guard,
                }
            }

            fn marker_contents(&self) -> String {
                std::fs::read_to_string(self.dir.join("marker")).unwrap_or_default()
            }

            fn build_contents(&self) -> String {
                std::fs::read_to_string(self.dir.join("marker.build")).unwrap_or_default()
            }
        }

        impl Drop for StubDotnet {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        /// Interrupt path: a registered running child is killed
        /// and its temp project removed, instead of orphaning the
        /// script and leaking the directory (SIGTERM repro).
        #[cfg(unix)]
        #[test]
        fn interrupt_cleanup_kills_child_and_removes_temp() {
            // Serialise with every other ACTIVE_CHILD user: a
            // parallel phase spawn would overwrite the slot and
            // this cleanup would kill that child instead.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = fresh_temp_dir().expect("temp dir");
            std::fs::write(dir.join("Program.cs"), "x").unwrap();
            let mut child = Command::new("sleep").arg("30").spawn().unwrap();
            let pid = child.id();
            register_active_child(pid, Some(dir.clone()), false, None);
            interrupt_cleanup();
            let status = child.wait().unwrap();
            assert!(!status.success(), "child was not killed: {status}");
            assert!(!dir.exists(), "temp dir leaked");
            // Second call with nothing registered is a no-op.
            interrupt_cleanup();
        }

        #[test]
        fn stub_dotnet_executes_script() {
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            assert!(stub.marker_contents().contains("run.dll"));
        }

        /// Child half of
        /// [`stub_dotnet_run_survives_extreme_umask`]: runs only
        /// when the parent test re-execs this binary with the
        /// umask in the environment (umask is process-wide, so
        /// setting it in-process would race the parallel tests).
        /// Without the environment it is a no-op.
        #[test]
        fn extreme_umask_run_csharp_child() {
            let Ok(mask) = std::env::var("OMR_CSHARP_EXTREME_UMASK_RUN_MASK") else {
                return;
            };
            let mask = u32::from_str_radix(&mask, 8).unwrap();
            // SAFETY: umask has no preconditions; this process
            // runs only this test (the parent passes `--exact`).
            unsafe { libc::umask(mask as libc::mode_t) };
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(
                out,
                RunCSharpOutcome::Executed,
                "run under umask {mask:o}; build marker: {:?}",
                stub.build_contents()
            );
            // The stub build read the project back (tfm from
            // `run.csproj`, SDK pin from `global.json`) and
            // created `bin/Release/<tfm>/run.dll` for the run
            // phase — all of which an inherited extreme umask
            // breaks (unreadable project files, `obj`/`bin`
            // minted without owner write).
            assert!(
                stub.build_contents().contains("tfm=net8.0"),
                "build under umask {mask:o} could not read the project: {:?}",
                stub.build_contents()
            );
            assert!(
                stub.build_contents().contains("8.0.404"),
                "build under umask {mask:o} could not read global.json: {:?}",
                stub.build_contents()
            );
            // Pin the child's mask itself, not just the outcome:
            // the owner bits are cleared, group/other restrictions
            // kept (`0777`/`0277` both become `0077`). A root test
            // runner bypasses permission checks, so the functional
            // assertions above alone cannot catch a regression.
            assert!(
                stub.build_contents().contains("build-umask=0077"),
                "build child inherited extreme umask {mask:o}: {:?}",
                stub.build_contents()
            );
            assert!(
                stub.marker_contents().contains("umask=0077"),
                "run child inherited extreme umask {mask:o}: {:?}",
                stub.marker_contents()
            );
            assert!(stub.marker_contents().contains("run.dll"));
        }

        /// Healing the temp dir and the project files is not
        /// enough under an extreme umask (`0777`, or `0277`
        /// stripping owner write): the `dotnet` child inherits
        /// the mask, so the `obj`/`bin`/NuGet-cache directories
        /// and files *it* creates are minted `0000`/`0500` and
        /// the build fails inside MSBuild (and the run phase
        /// could not read the DLL). The child must get a mask
        /// with the owner bits cleared, group/other restrictions
        /// preserved.
        #[test]
        fn stub_dotnet_run_survives_extreme_umask() {
            for mask in [0o777u32, 0o277] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "csharp_runner::tests::stub_tests::extreme_umask_run_csharp_child",
                        "--nocapture",
                    ])
                    .env("OMR_CSHARP_EXTREME_UMASK_RUN_MASK", format!("{mask:o}"))
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "stub run under umask {mask:o} failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }

        #[test]
        fn stub_dotnet_run_phase_keeps_process_working_directory() {
            // The script's `Main` ran in-process in the specified
            // design, so its relative file paths resolved against
            // the recorder's working directory — like every other
            // file command. The build must stay in the throwaway
            // project, but the run phase must not move the script
            // there: a relative read missed the file beside the
            // launch folder and a relative write landed in a temp
            // folder deleted on completion.
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            let cwd_of = |text: &str| {
                text.split_whitespace()
                    .find_map(|tok| tok.strip_prefix("cwd="))
                    .map(|cwd| std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd)))
                    .expect("cwd recorded")
            };
            let process_cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
            assert_eq!(
                cwd_of(&stub.marker_contents()),
                process_cwd,
                "run phase moved the script out of the process working directory: {}",
                stub.marker_contents()
            );
            assert_ne!(
                cwd_of(&stub.build_contents()),
                process_cwd,
                "build phase must stay in the throwaway project: {}",
                stub.build_contents()
            );
        }

        #[test]
        fn stub_dotnet_compile_error_reports_line() {
            let _stub = StubDotnet::new("compile-error");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(
                out,
                RunCSharpOutcome::CompileError("Line 3: ; expected".to_string())
            );
        }

        #[test]
        fn stub_dotnet_crash_surfaces_stderr_exception() {
            // A script that throws: dotnet prints the unhandled
            // exception to stderr and exits non-zero. In the GUI
            // there is no console, so inherited stderr is invisible
            // and the user only saw "exited with code N" with no
            // hint what threw. The outcome must carry the exception.
            let _stub = StubDotnet::new("crash");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            let debug = format!("{out:?}");
            assert!(
                debug.contains("InvalidOperationException") && debug.contains("boom from script"),
                "crash outcome lost the stderr exception: {debug}"
            );
        }

        #[test]
        fn stub_dotnet_stdout_spew_over_pipe_buffer_still_executes() {
            // Script stdout is piped (captured for the GUI log), so
            // it must be drained concurrently: reading only after
            // exit would deadlock a spewing script on the ~64 KiB
            // pipe buffer. 256 KiB of Console output must not stall
            // or fail the run.
            let stub = StubDotnet::new("stdout-spew");
            let start = Instant::now();
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            assert!(stub.marker_contents().contains("run.dll"));
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "spewing script stalled playback: {:?}",
                start.elapsed()
            );
        }

        #[test]
        fn stub_dotnet_crash_without_stderr_surfaces_stdout() {
            // A script that prints its diagnostics to stdout and
            // exits non-zero with no stderr report: the outcome
            // must carry the stdout tail instead of a bare code
            // (in the GUI the printed line was previously lost).
            let _stub = StubDotnet::new("stdout-crash");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            match out {
                RunCSharpOutcome::NonZeroExit(3, detail) => {
                    assert!(
                        detail.contains("printed before crash"),
                        "stdout lost from crash detail: {detail}"
                    );
                }
                other => panic!("expected NonZeroExit(3, ..), got {other:?}"),
            }
        }

        #[test]
        fn stub_dotnet_windowsdesktop_picks_winforms_tfm() {
            let stub = StubDotnet::new("windowsdesktop");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            // The stub creates both DLLs, so prove the winforms one ran.
            assert!(stub.marker_contents().contains("net9.0-windows"));
        }

        #[test]
        fn stub_dotnet_stop_kills_running_script() {
            let _stub = StubDotnet::new("sleep");
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let stopper = {
                let stopped = std::sync::Arc::clone(&stopped);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    stopped.store(true, Ordering::SeqCst);
                })
            };
            let start = Instant::now();
            let stopped_flag = std::sync::Arc::clone(&stopped);
            let out = run_csharp("class Program { static void Main() {} }", &|| {
                stopped_flag.load(Ordering::SeqCst)
            });
            let _ = stopper.join();
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "stop did not kill the child promptly"
            );
        }

        #[test]
        fn stub_dotnet_stop_kills_hung_runtime_probe() {
            // A hung `dotnet --list-runtimes` (broken SDK, first-run
            // stall) must not wedge playback: stop kills the probe just
            // like the build/run phases.
            let _stub = StubDotnet::new("probe-sleep");
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let stopper = {
                let stopped = std::sync::Arc::clone(&stopped);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    stopped.store(true, Ordering::SeqCst);
                })
            };
            let start = Instant::now();
            let stopped_flag = std::sync::Arc::clone(&stopped);
            let out = run_csharp("class Program { static void Main() {} }", &|| {
                stopped_flag.load(Ordering::SeqCst)
            });
            let _ = stopper.join();
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "stop did not kill the hung probe promptly"
            );
        }

        #[test]
        fn stub_dotnet_probe_spew_over_pipe_buffer_still_executes() {
            // The probe stdout is a pipe: reading it only after the
            // child exits deadlocks a spewing probe on the ~64 KiB
            // pipe buffer until the 30 s probe timeout kills it and
            // the script never runs. Drain concurrently instead.
            let stub = StubDotnet::new("probe-spew");
            let start = Instant::now();
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            assert!(stub.marker_contents().contains("run.dll"));
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "spewing probe stalled playback: {:?}",
                start.elapsed()
            );
        }

        #[test]
        fn stub_dotnet_stop_kills_grandchild_processes() {
            // A script that spawns its own child (`Process.Start`,
            // a shell helper) must not leave that grandchild running
            // as an orphan when playback stops: killing only the
            // direct `dotnet` child left it alive (reproduced with
            // the real binary + SIGINT before this fix).
            let stub = StubDotnet::new("grandchild");
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let stopper = {
                let stopped = std::sync::Arc::clone(&stopped);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(700));
                    stopped.store(true, Ordering::SeqCst);
                })
            };
            let stopped_flag = std::sync::Arc::clone(&stopped);
            let out = run_csharp("class Program { static void Main() {} }", &|| {
                stopped_flag.load(Ordering::SeqCst)
            });
            let _ = stopper.join();
            assert_eq!(out, RunCSharpOutcome::Stopped);
            let grandchild: i32 = stub
                .marker_contents()
                .lines()
                .next()
                .and_then(|l| l.trim().parse().ok())
                .expect("grandchild pid recorded");
            // Poll briefly: SIGKILL delivery is not instantaneous.
            let mut alive = true;
            for _ in 0..40 {
                // SAFETY: kill(pid, 0) is a pure existence probe.
                alive = unsafe { libc::kill(grandchild, 0) } == 0;
                if !alive {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if alive {
                // Do not leak the orphan into the test machine.
                // SAFETY: pid recorded by our own stub child.
                unsafe { libc::kill(grandchild, libc::SIGKILL) };
            }
            assert!(!alive, "grandchild {grandchild} survived playback stop");
        }

        /// Poll until `pid` is gone (SIGKILL delivery and init's
        /// reaping of a reparented grandchild are not instant).
        /// Returns whether it was still alive at the deadline;
        /// kills it in that case so a failure leaks no orphan.
        fn poll_pid_dead(pid: i32) -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut alive = true;
            while Instant::now() < deadline {
                // SAFETY: kill(pid, 0) is a pure existence probe.
                alive = unsafe { libc::kill(pid, 0) } == 0;
                if !alive {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if alive {
                // SAFETY: pid recorded by our own stub child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            alive
        }

        fn pid_alive(pid: i32) -> bool {
            // SAFETY: kill(pid, 0) is a pure existence probe.
            (unsafe { libc::kill(pid, 0) }) == 0
        }

        /// The grandchild pid recorded first in the marker must be
        /// dead within a deadline.
        fn assert_recorded_grandchild_dead(stub: &StubDotnet, phase: &str) {
            let grandchild: i32 = stub
                .marker_contents()
                .lines()
                .next()
                .and_then(|l| l.trim().parse().ok())
                .expect("grandchild pid recorded");
            assert!(
                !poll_pid_dead(grandchild),
                "daemonised {phase} grandchild {grandchild} survived playback stop"
            );
        }

        #[test]
        fn stub_dotnet_stop_kills_daemonised_grandchildren() {
            // A grandchild that double-forks is orphaned from its
            // intermediate parent: on macOS the ppid chain back to
            // the `dotnet` child is then gone (on Linux subreaper
            // adoption keeps it), so enumeration alone left it
            // running after stop (holding
            // the stdout pipe / temp project). Probe and build have
            // no stdin and the run phase here has none either, so
            // each phase runs in its own process group and stop
            // group-kills it. One test, three phases, because the
            // stub env is process-global and serialised anyway.
            for (mode, phase) in [
                ("probe-grandchild-daemon", "probe"),
                ("build-grandchild-daemon", "build"),
                ("grandchild-daemon", "run"),
            ] {
                // Run phase: stdin must not be a terminal or the
                // script deliberately stays in our foreground group
                // (Console.ReadLine) and this net is off. Point fd 0
                // at /dev/null for the whole run, restored on drop;
                // the stub tests are serialised by ENV_LOCK.
                struct StdinDevNull {
                    saved: i32,
                }
                impl Drop for StdinDevNull {
                    fn drop(&mut self) {
                        if self.saved >= 0 {
                            // SAFETY: restoring the fd saved in the test.
                            unsafe {
                                libc::dup2(self.saved, 0);
                                libc::close(self.saved);
                            }
                        }
                    }
                }
                let _stdin = if phase == "run" {
                    // SAFETY: dup/open/dup2 on fds owned by the test.
                    unsafe {
                        let saved = libc::dup(0);
                        if saved >= 0 {
                            let fd = libc::open(
                                b"/dev/null\0".as_ptr() as *const libc::c_char,
                                libc::O_RDONLY,
                            );
                            assert!(fd >= 0, "open /dev/null failed");
                            assert_eq!(libc::dup2(fd, 0), 0);
                            libc::close(fd);
                        }
                        Some(StdinDevNull { saved })
                    }
                } else {
                    None
                };
                let (stub, out, _elapsed) =
                    run_csharp_stopping_after(mode, Duration::from_millis(700));
                assert_eq!(out, RunCSharpOutcome::Stopped, "{phase} phase");
                assert_recorded_grandchild_dead(&stub, phase);
            }
        }

        #[test]
        fn wait_child_timeout_kills_daemonised_grandchild() {
            // The timeout arm (probe 30 s / build 5 min in
            // production — too long to drive through `run_csharp`)
            // must tree-kill exactly like stop, daemonised
            // grandchild included.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = fresh_temp_dir().expect("temp dir");
            let marker = dir.join("grandchild-pid");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg("( sleep 30 & echo $! > \"$1\" ); sleep 30")
                .arg("sh")
                .arg(&marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (mut child, mut tracker) = spawn_dotnet(&mut cmd, None, true).expect("spawn sh");
            let pid = child.id();
            // Wait until the grandchild exists and is recorded, so
            // the timeout cannot fire before it forks.
            let deadline = Instant::now() + Duration::from_secs(5);
            let grandchild: i32 = loop {
                if let Some(pid) = std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                {
                    break pid;
                }
                assert!(Instant::now() < deadline, "grandchild never recorded");
                std::thread::sleep(Duration::from_millis(20));
            };
            let outcome = wait_child(
                &mut child,
                &|| false,
                Some(Duration::from_millis(300)),
                true,
                &mut tracker,
            );
            clear_active_child(pid);
            assert!(matches!(outcome, WaitOutcome::TimedOut));
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut alive = true;
            while Instant::now() < deadline {
                // SAFETY: kill(pid, 0) is a pure existence probe.
                alive = unsafe { libc::kill(grandchild, 0) } == 0;
                if !alive {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if alive {
                // SAFETY: pid recorded by our own stub child.
                unsafe { libc::kill(grandchild, libc::SIGKILL) };
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                !alive,
                "daemonised grandchild {grandchild} survived timeout"
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn stub_dotnet_stop_kills_setsid_grandchildren_all_phases() {
            // A grandchild that calls `setsid` and is then
            // orphaned escapes the group kill (new session). The
            // Linux descendant tracker records it (pid +
            // starttime) — the intermediate keeps the ppid chain
            // intact for 0.4 s here, and subreaper adoption keeps
            // it visible after that — and stop must kill it in
            // every phase.
            // Stop is keyed off the marker appearing (plus 0.7 s,
            // so the intermediate has exited and the grandchild
            // is orphaned) rather than a fixed delay, so phase
            // latency under load cannot fire stop too early.
            for (mode, phase) in [
                ("probe-grandchild-setsid", "probe"),
                ("build-grandchild-setsid", "build"),
                ("grandchild-setsid", "run"),
            ] {
                let stub = StubDotnet::new(mode);
                // An unrelated process the tracker must never
                // touch: not a descendant of any phase child.
                let mut unrelated = Command::new("sleep").arg("30").spawn().unwrap();
                let unrelated_pid = unrelated.id() as i32;
                let stopped = std::sync::Arc::new(AtomicBool::new(false));
                let stopper = {
                    let stopped = std::sync::Arc::clone(&stopped);
                    let marker = stub.dir.join("marker");
                    std::thread::spawn(move || {
                        let deadline = Instant::now() + Duration::from_secs(10);
                        loop {
                            let recorded = std::fs::read_to_string(&marker)
                                .map(|c| {
                                    c.lines()
                                        .next()
                                        .and_then(|l| l.trim().parse::<i32>().ok())
                                        .is_some()
                                })
                                .unwrap_or(false);
                            if recorded || Instant::now() >= deadline {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        std::thread::sleep(Duration::from_millis(700));
                        stopped.store(true, Ordering::SeqCst);
                    })
                };
                let stopped_flag = std::sync::Arc::clone(&stopped);
                let out = run_csharp("class Program { static void Main() {} }", &|| {
                    stopped_flag.load(Ordering::SeqCst)
                });
                let _ = stopper.join();
                let unrelated_alive = pid_alive(unrelated_pid);
                let _ = unrelated.kill();
                let _ = unrelated.wait();
                assert_eq!(out, RunCSharpOutcome::Stopped, "{phase} phase");
                assert_recorded_grandchild_dead(&stub, phase);
                assert!(
                    unrelated_alive,
                    "{phase} phase stop killed an unrelated process"
                );
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn wait_child_timeout_kills_setsid_grandchild() {
            // The timeout arm must kill a recorded `setsid`
            // grandchild exactly like stop, even with its own
            // process group (which `setsid` escapes). Timeout is
            // 900 ms from marker appearance: the intermediate
            // exits at 0.4 s, orphaning the grandchild well
            // before the timeout, and the tracker polls
            // throughout the window (densely at first, then
            // every 50 ms).
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = fresh_temp_dir().expect("temp dir");
            let marker = dir.join("grandchild-pid");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg("( setsid sleep 30 & echo $! > \"$1\"; sleep 0.4 ) & sleep 30")
                .arg("sh")
                .arg(&marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (mut child, mut tracker) = spawn_dotnet(&mut cmd, None, true).expect("spawn sh");
            let pid = child.id();
            let deadline = Instant::now() + Duration::from_secs(5);
            let grandchild: i32 = loop {
                if let Some(pid) = std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                {
                    break pid;
                }
                assert!(Instant::now() < deadline, "grandchild never recorded");
                std::thread::sleep(Duration::from_millis(20));
            };
            let outcome = wait_child(
                &mut child,
                &|| false,
                Some(Duration::from_millis(900)),
                true,
                &mut tracker,
            );
            clear_active_child(pid);
            assert!(matches!(outcome, WaitOutcome::TimedOut));
            let alive = poll_pid_dead(grandchild);
            let _ = std::fs::remove_dir_all(&dir);
            assert!(!alive, "setsid grandchild {grandchild} survived timeout");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn interrupt_cleanup_kills_setsid_grandchild() {
            // Interrupt cleanup shares the tracker record: a
            // `setsid` grandchild already orphaned from its
            // intermediate parent (own session; adopted by the
            // phase child as subreaper) when the recorder is
            // interrupted must die with the child, and the temp
            // project is removed.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = fresh_temp_dir().expect("temp dir");
            std::fs::write(dir.join("Program.cs"), "x").unwrap();
            let marker = dir.join("grandchild-pid");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg("( setsid sleep 30 & echo $! > \"$1\"; sleep 0.4 ) & sleep 30")
                .arg("sh")
                .arg(&marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (mut child, mut tracker) =
                spawn_dotnet(&mut cmd, Some(dir.clone()), true).expect("spawn sh");
            let deadline = Instant::now() + Duration::from_secs(5);
            let grandchild: i32 = loop {
                if let Some(pid) = std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                {
                    break pid;
                }
                assert!(Instant::now() < deadline, "grandchild never recorded");
                std::thread::sleep(Duration::from_millis(20));
            };
            // Wait until the intermediate has exited and the
            // grandchild is adopted by the phase child, so the
            // group kill cannot reach it (own session) and only
            // the adoption/tracker nets can.
            let root_pid = child.id();
            loop {
                let ppid = std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                    .ok()
                    .and_then(|stat| parse_stat_ppid(&stat));
                if ppid == Some(root_pid) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "grandchild never adopted (ppid {ppid:?})"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            interrupt_cleanup();
            tracker.finish();
            let status = child.wait().unwrap();
            assert!(!status.success(), "child was not killed: {status}");
            assert!(!dir.exists(), "temp dir leaked");
            assert!(
                !poll_pid_dead(grandchild),
                "setsid grandchild {grandchild} survived interrupt cleanup"
            );
        }

        /// This process's `PR_SET_CHILD_SUBREAPER` state (37 is
        /// `PR_GET_CHILD_SUBREAPER`; `libc` does not expose the
        /// constant on Linux/glibc).
        #[cfg(target_os = "linux")]
        fn own_subreaper_state() -> libc::c_int {
            let mut state: libc::c_int = -1;
            // SAFETY: prctl writes one c_int through the pointer.
            let rc = unsafe {
                libc::prctl(37, &mut state as *mut libc::c_int as libc::c_ulong, 0, 0, 0)
            };
            assert_eq!(rc, 0, "PR_GET_CHILD_SUBREAPER failed");
            state
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn instant_setsid_daemon_adopted_and_killed_on_stop_timeout_interrupt() {
            // The hard case for polling: the intermediate parent
            // exits immediately (no 0.4 s window), so the `setsid`
            // grandchild is orphaned before any tracker sweep can
            // see the ppid chain. It must still die on stop,
            // timeout, and interrupt — which requires it to be
            // adopted by the phase child (ppid == phase child)
            // rather than reparented to init. An unrelated direct
            // child of this process must keep its exit status
            // (nothing here may reap it) and an unrelated sleeper
            // must stay alive; this process's own subreaper state
            // must be untouched.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let subreaper_before = own_subreaper_state();
            for arm in ["stop", "timeout", "interrupt"] {
                let dir = fresh_temp_dir().expect("temp dir");
                let marker = dir.join("grandchild-pid");
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg("( setsid sleep 30 & echo $! > \"$1\" ) & sleep 30")
                    .arg("sh")
                    .arg(&marker)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut unrelated_sleeper = Command::new("sleep").arg("30").spawn().unwrap();
                let unrelated_sleeper_pid = unrelated_sleeper.id() as i32;
                let mut unrelated_exiter = Command::new("/bin/sh")
                    .args(["-c", "sleep 0.2; exit 7"])
                    .spawn()
                    .unwrap();
                let (mut child, mut tracker) =
                    spawn_dotnet(&mut cmd, Some(dir.clone()), true).expect("spawn sh");
                let root_pid = child.id();
                let deadline = Instant::now() + Duration::from_secs(5);
                let grandchild: i32 = loop {
                    if let Some(pid) = std::fs::read_to_string(&marker)
                        .ok()
                        .and_then(|s| s.trim().parse().ok())
                    {
                        break pid;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "{arm}: grandchild never recorded"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                };
                // Wait for the intermediate to exit and the
                // grandchild to be adopted by the phase child.
                let mut adopted = false;
                while Instant::now() < deadline {
                    let ppid = std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                        .ok()
                        .and_then(|stat| parse_stat_ppid(&stat));
                    if ppid == Some(root_pid) {
                        adopted = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !adopted {
                    // Clean up before failing so no orphan leaks.
                    // SAFETY: pids recorded/spawned by this test.
                    unsafe { libc::kill(grandchild, libc::SIGKILL) };
                    let _ = child.kill();
                    let _ = child.wait();
                    tracker.finish();
                    clear_active_child(root_pid);
                    let _ = unrelated_sleeper.kill();
                    let _ = unrelated_sleeper.wait();
                    let _ = unrelated_exiter.wait();
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!(
                        "{arm}: instant setsid grandchild {grandchild} was not adopted \
                         by phase child {root_pid} (orphaned to init before any sweep)"
                    );
                }
                match arm {
                    "stop" => {
                        let outcome = wait_child(&mut child, &|| true, None, true, &mut tracker);
                        assert!(matches!(outcome, WaitOutcome::Stopped), "{arm}");
                    }
                    "timeout" => {
                        let outcome = wait_child(
                            &mut child,
                            &|| false,
                            Some(Duration::from_millis(200)),
                            true,
                            &mut tracker,
                        );
                        assert!(matches!(outcome, WaitOutcome::TimedOut), "{arm}");
                    }
                    _ => {
                        interrupt_cleanup();
                        tracker.finish();
                        let status = child.wait().unwrap();
                        assert!(!status.success(), "{arm}: child not killed: {status}");
                    }
                }
                clear_active_child(root_pid);
                let grandchild_alive = poll_pid_dead(grandchild);
                let sleeper_alive = pid_alive(unrelated_sleeper_pid);
                let _ = unrelated_sleeper.kill();
                let _ = unrelated_sleeper.wait();
                let exiter_status = unrelated_exiter.wait().unwrap();
                let _ = std::fs::remove_dir_all(&dir);
                assert!(
                    !grandchild_alive,
                    "{arm}: instant setsid grandchild {grandchild} survived"
                );
                assert!(sleeper_alive, "{arm}: unrelated sleeper was killed");
                assert_eq!(
                    exiter_status.code(),
                    Some(7),
                    "{arm}: unrelated child's exit status was stolen or lost"
                );
            }
            assert_eq!(
                own_subreaper_state(),
                subreaper_before,
                "recorder process subreaper state changed"
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn instant_setsid_daemon_survives_normal_completion() {
            // Adoption must not turn normal completion into a
            // kill: the phase child exits 0 with an instantly
            // daemonised `setsid` helper still running; the
            // helper is left alone (reparented to init once the
            // phase child is gone), and an unrelated child's exit
            // status is still ours to collect.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = fresh_temp_dir().expect("temp dir");
            let marker = dir.join("grandchild-pid");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg("( setsid sleep 30 & echo $! > \"$1\" ); sleep 0.3")
                .arg("sh")
                .arg(&marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut unrelated_exiter = Command::new("/bin/sh")
                .args(["-c", "sleep 0.1; exit 7"])
                .spawn()
                .unwrap();
            let (mut child, mut tracker) =
                spawn_dotnet(&mut cmd, Some(dir.clone()), true).expect("spawn sh");
            let root_pid = child.id();
            let outcome = wait_child(&mut child, &|| false, None, true, &mut tracker);
            clear_active_child(root_pid);
            assert!(
                matches!(outcome, WaitOutcome::Finished(status) if status.success()),
                "phase child did not finish normally"
            );
            let grandchild: i32 = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .expect("grandchild pid recorded");
            std::thread::sleep(Duration::from_millis(300));
            let alive = pid_alive(grandchild);
            // SAFETY: pid recorded by our own stub child.
            unsafe { libc::kill(grandchild, libc::SIGKILL) };
            let exiter_status = unrelated_exiter.wait().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                alive,
                "normal completion killed instant setsid grandchild {grandchild}"
            );
            assert_eq!(exiter_status.code(), Some(7));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn stub_dotnet_normal_completion_leaves_setsid_grandchild_and_unrelated() {
            // Normal completion discards the tracker record: a
            // detached `setsid` helper the script left running
            // (recorded during its 0.4 s ppid window, orphaned
            // before the script exits at 0.6 s) and an unrelated
            // process must both survive a successful run.
            let stub = StubDotnet::new("setsid-detached");
            let mut unrelated = Command::new("sleep").arg("30").spawn().unwrap();
            let unrelated_pid = unrelated.id() as i32;
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            let grandchild: i32 = stub
                .marker_contents()
                .lines()
                .next()
                .and_then(|l| l.trim().parse().ok())
                .expect("grandchild pid recorded");
            // Give any (buggy) delayed kill a chance to land;
            // the tracker thread is joined at completion, so
            // nothing may act after this point.
            std::thread::sleep(Duration::from_millis(300));
            let grandchild_alive = pid_alive(grandchild);
            let unrelated_alive = pid_alive(unrelated_pid);
            // Clean up both sleepers whatever the verdict.
            // SAFETY: pid recorded by our own stub child.
            unsafe { libc::kill(grandchild, libc::SIGKILL) };
            let _ = unrelated.kill();
            let _ = unrelated.wait();
            assert!(
                grandchild_alive,
                "normal completion killed detached grandchild {grandchild}"
            );
            assert!(
                unrelated_alive,
                "normal completion killed an unrelated process"
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn stop_or_timeout_pending_at_phase_exit_kills_instant_setsid_daemon() {
            // The phase-exit race: stop is pressed (or the
            // timeout expires) while the phase child is still
            // alive, but the child — which has just daemonised a
            // `setsid` grandchild and exits immediately — is
            // observed exited before the wait loop next checks
            // stop/timeout. The pending stop/timeout must win
            // over the exit: the recorded daemon dies instead of
            // escaping to init as if the phase had completed
            // normally. The test reaps the child itself before
            // calling `wait_child`, which is exactly the state
            // the wait loop sees when exit beats its next poll;
            // that makes the race deterministic. An unrelated
            // sleeper and an unrelated child's exit status must
            // be untouched.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for arm in ["stop", "timeout"] {
                let dir = fresh_temp_dir().expect("temp dir");
                let marker = dir.join("grandchild-pid");
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg("( setsid sleep 30 & echo $! > \"$1\" ); sleep 0.3")
                    .arg("sh")
                    .arg(&marker)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut unrelated_sleeper = Command::new("sleep").arg("30").spawn().unwrap();
                let unrelated_sleeper_pid = unrelated_sleeper.id() as i32;
                let mut unrelated_exiter = Command::new("/bin/sh")
                    .args(["-c", "sleep 0.1; exit 7"])
                    .spawn()
                    .unwrap();
                let (mut child, mut tracker) =
                    spawn_dotnet(&mut cmd, Some(dir.clone()), true).expect("spawn sh");
                let root_pid = child.id();
                // Phase child exits on its own (0.3 s); the
                // supervisor then holds the adopted daemon for
                // the decision, so `wait_child` first observes
                // the phase exit with stop/timeout pending.
                std::thread::sleep(Duration::from_millis(600));
                let grandchild: i32 = std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .expect("grandchild pid recorded");
                let outcome = wait_child(
                    &mut child,
                    &|| arm == "stop",
                    (arm == "timeout").then_some(Duration::ZERO),
                    true,
                    &mut tracker,
                );
                clear_active_child(root_pid);
                let grandchild_alive = poll_pid_dead(grandchild);
                let sleeper_alive = pid_alive(unrelated_sleeper_pid);
                // Clean up whatever survived before asserting.
                // SAFETY: pid recorded by our own stub child.
                unsafe { libc::kill(grandchild, libc::SIGKILL) };
                let _ = unrelated_sleeper.kill();
                let _ = unrelated_sleeper.wait();
                let exiter_status = unrelated_exiter.wait().unwrap();
                let _ = std::fs::remove_dir_all(&dir);
                assert!(
                    matches!(
                        (&arm, &outcome),
                        (&"stop", WaitOutcome::Stopped) | (&"timeout", WaitOutcome::TimedOut)
                    ),
                    "{arm}: pending {arm} lost to phase exit"
                );
                assert!(
                    !grandchild_alive,
                    "{arm}: instant setsid grandchild {grandchild} survived phase exit"
                );
                assert!(sleeper_alive, "{arm}: unrelated sleeper was killed");
                assert_eq!(
                    exiter_status.code(),
                    Some(7),
                    "{arm}: unrelated child's exit status was stolen or lost"
                );
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn supervisor_holds_instant_daemon_past_phase_exit_until_decision() {
            // The residual this closes: the phase child
            // daemonises a `setsid` grandchild, orphans it, and
            // exits immediately — inside one sweep interval, so
            // no poll sweep can be relied on to have recorded
            // the daemon, and with the subreaper on the phase
            // child it reparented to init at phase exit. The
            // supervisor must adopt it and hold it past the
            // phase exit until the recorder decides: pending
            // stop/timeout kills it, normal completion leaves
            // it running. The tracker poller is stopped right
            // after spawn so the kill cannot be credited to a
            // lucky sweep recording the daemon in time; the
            // daemon must still be the supervisor's child long
            // after the phase exited.
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let subreaper_before = own_subreaper_state();
            for arm in ["stop", "timeout", "normal"] {
                let dir = fresh_temp_dir().expect("temp dir");
                let marker = dir.join("grandchild-pid");
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg("( setsid sleep 30 >/dev/null 2>&1 & echo $! > \"$1\" ); exit 0")
                    .arg("sh")
                    .arg(&marker)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut unrelated_sleeper = Command::new("sleep").arg("30").spawn().unwrap();
                let unrelated_sleeper_pid = unrelated_sleeper.id() as i32;
                let mut unrelated_exiter = Command::new("/bin/sh")
                    .args(["-c", "sleep 0.1; exit 7"])
                    .spawn()
                    .unwrap();
                let (mut child, mut tracker) =
                    spawn_dotnet(&mut cmd, Some(dir.clone()), true).expect("spawn sh");
                let root_pid = child.id();
                tracker.finish();
                // Phase exits at once; wait well past every
                // sweep interval, then prove the daemon is
                // still held by the supervisor (ppid == root),
                // not orphaned to init.
                let deadline = Instant::now() + Duration::from_secs(5);
                let grandchild: i32 = loop {
                    if let Some(pid) = std::fs::read_to_string(&marker)
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                    {
                        break pid;
                    }
                    assert!(Instant::now() < deadline, "{arm}: daemon never recorded");
                    std::thread::sleep(Duration::from_millis(10));
                };
                std::thread::sleep(Duration::from_millis(400));
                let held_ppid = std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                    .ok()
                    .and_then(|stat| parse_stat_ppid(&stat));
                assert_eq!(
                    held_ppid,
                    Some(root_pid),
                    "{arm}: daemon not held by supervisor past phase exit (ppid {held_ppid:?})"
                );
                let outcome = wait_child(
                    &mut child,
                    &|| arm == "stop",
                    (arm == "timeout").then_some(Duration::ZERO),
                    true,
                    &mut tracker,
                );
                clear_active_child(root_pid);
                let grandchild_alive = if arm == "normal" {
                    std::thread::sleep(Duration::from_millis(300));
                    pid_alive(grandchild)
                } else {
                    poll_pid_dead(grandchild)
                };
                let sleeper_alive = pid_alive(unrelated_sleeper_pid);
                // Clean up whatever survived before asserting.
                // SAFETY: pid recorded by our own stub child.
                unsafe { libc::kill(grandchild, libc::SIGKILL) };
                let _ = unrelated_sleeper.kill();
                let _ = unrelated_sleeper.wait();
                let exiter_status = unrelated_exiter.wait().unwrap();
                let _ = std::fs::remove_dir_all(&dir);
                match arm {
                    "stop" => assert!(matches!(outcome, WaitOutcome::Stopped), "stop arm outcome"),
                    "timeout" => assert!(
                        matches!(outcome, WaitOutcome::TimedOut),
                        "timeout arm outcome"
                    ),
                    _ => assert!(
                        matches!(outcome, WaitOutcome::Finished(status) if status.success()),
                        "normal arm outcome"
                    ),
                }
                assert_eq!(
                    grandchild_alive,
                    arm == "normal",
                    "{arm}: daemon alive={grandchild_alive}"
                );
                assert!(sleeper_alive, "{arm}: unrelated sleeper was killed");
                assert_eq!(
                    exiter_status.code(),
                    Some(7),
                    "{arm}: unrelated child's exit status was stolen or lost"
                );
            }
            assert_eq!(
                own_subreaper_state(),
                subreaper_before,
                "recorder process subreaper state changed"
            );
        }

        /// Run the stub with stop landing `delay` after start;
        /// returns the stub (for marker cleanup), outcome, elapsed.
        fn run_csharp_stopping_after(
            mode: &str,
            delay: Duration,
        ) -> (StubDotnet, RunCSharpOutcome, Duration) {
            let stub = StubDotnet::new(mode);
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let stopper = {
                let stopped = std::sync::Arc::clone(&stopped);
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    stopped.store(true, Ordering::SeqCst);
                })
            };
            let start = Instant::now();
            let stopped_flag = std::sync::Arc::clone(&stopped);
            let out = run_csharp("class Program { static void Main() {} }", &|| {
                stopped_flag.load(Ordering::SeqCst)
            });
            let elapsed = start.elapsed();
            let _ = stopper.join();
            (stub, out, elapsed)
        }

        /// Kill the grandchild whose pid the stub recorded first in
        /// the marker, so a pipe-holding `sleep 30` is not leaked
        /// into the test machine (abandoning the drain must not kill
        /// it — that is the point — so the test cleans up itself).
        fn kill_recorded_grandchild(stub: &StubDotnet) {
            if let Some(pid) = stub
                .marker_contents()
                .lines()
                .next()
                .and_then(|l| l.trim().parse::<i32>().ok())
            {
                // SAFETY: pid recorded by our own stub child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }

        #[test]
        fn stub_dotnet_stop_during_post_exit_drain_returns_promptly() {
            // The script exits at once but a grandchild holds both
            // pipes: playback then sits in the post-exit drain bound
            // (2 s). Stop pressed during that drain must abandon it
            // promptly, not wait the bound out. Stop lands at 700 ms,
            // long after the stub child exited into the drain.
            let (stub, out, elapsed) =
                run_csharp_stopping_after("drain-grandchild", Duration::from_millis(700));
            kill_recorded_grandchild(&stub);
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                elapsed < Duration::from_millis(1500),
                "stop during post-exit drain waited out the bound: {elapsed:?}"
            );
        }

        #[test]
        fn stub_dotnet_stop_during_crash_drain_returns_promptly() {
            // Same pipe-holding grandchild on the non-zero arm, which
            // drains stdout then stderr (up to ~4 s): stop during the
            // drain returns Stopped promptly instead of holding
            // playback finish for both bounds and then surfacing a
            // crash dialog the user already stopped past.
            let (stub, out, elapsed) =
                run_csharp_stopping_after("drain-grandchild-crash", Duration::from_millis(700));
            kill_recorded_grandchild(&stub);
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                elapsed < Duration::from_millis(1500),
                "stop during crash drain waited out the bounds: {elapsed:?}"
            );
        }

        #[test]
        fn stub_dotnet_stop_during_probe_drain_returns_promptly() {
            // The probe child exits but a grandchild holds its stdout
            // pipe: stop during the probe's post-exit drain abandons
            // it promptly (previously the full 2 s, then a bogus
            // DotnetMissing from the empty tail).
            let (stub, out, elapsed) =
                run_csharp_stopping_after("probe-drain-grandchild", Duration::from_millis(700));
            kill_recorded_grandchild(&stub);
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                elapsed < Duration::from_millis(1500),
                "stop during probe drain waited out the bound: {elapsed:?}"
            );
        }

        #[test]
        fn stub_dotnet_post_exit_drain_without_stop_collects_late_output() {
            // No stop: the drain must still wait for pipe EOF within
            // its bound and collect output a grandchild writes after
            // the script itself exited — abandoning early would lose
            // the crash detail. The helper writes at 1 s, so the run
            // takes ~1 s, well under the 2 s + 2 s bounds.
            let _stub = StubDotnet::new("drain-late-crash");
            let start = Instant::now();
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            let elapsed = start.elapsed();
            match out {
                RunCSharpOutcome::NonZeroExit(3, detail) => {
                    assert!(
                        detail.contains("late boom"),
                        "late grandchild output lost from crash detail: {detail}"
                    );
                }
                other => panic!("expected NonZeroExit(3, ..), got {other:?}"),
            }
            assert!(
                elapsed >= Duration::from_millis(900),
                "drain returned before the late output arrived: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_millis(3500),
                "drain waited out its bounds despite EOF: {elapsed:?}"
            );
        }

        #[test]
        fn already_stopped_playback_never_runs_script() {
            // Stop landed between the engine's boundary check and this
            // command: nothing may build or run.
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| true);
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(stub.marker_contents().is_empty());
        }

        #[test]
        fn stub_dotnet_sdk_older_than_runtime_builds_for_sdk_and_rolls_forward() {
            // A newer runtime installed by another app (9.0) with
            // only an older SDK (8.0) is a common machine shape.
            // Targeting the runtime's version makes `dotnet build`
            // fail NETSDK1045 even though the SDK can build net8.0
            // and the 9.0 runtime can run it with roll-forward.
            let stub = StubDotnet::new("sdk-older-than-runtime");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            assert!(
                stub.build_contents().contains("tfm=net8.0"),
                "build did not target the SDK version: {}",
                stub.build_contents()
            );
            assert!(
                stub.marker_contents().contains("rollforward=LatestMajor"),
                "run did not enable roll-forward: {}",
                stub.marker_contents()
            );
        }

        #[test]
        fn stub_dotnet_runtime_without_sdk_reports_missing_sdk() {
            // Runtime-only install: `dotnet` exists and lists
            // runtimes, but nothing can build the script. That is
            // not a compile error in the user's code and must not
            // be reported as one.
            let stub = StubDotnet::new("no-sdk");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            match out {
                RunCSharpOutcome::Error(msg) => {
                    assert!(msg.contains("no .NET SDK"), "unclear message: {msg}")
                }
                other => panic!("expected missing-SDK error, got {other:?}"),
            }
            assert!(stub.build_contents().is_empty(), "build was attempted");
        }

        #[test]
        fn stub_dotnet_build_disables_build_servers() {
            // MSBuild node-reuse and the shared compiler server are
            // daemons that outlive `dotnet build` by design: they
            // survive playback stop, keep the throwaway project
            // locked (temp-dir removal then fails silently), and
            // linger for minutes after every RUN CSHARP. The build
            // must opt out of both.
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            let build = stub.build_contents();
            assert!(
                build.contains("UseSharedCompilation=false"),
                "compiler server not disabled: {build}"
            );
            assert!(
                build.contains("MSBUILDDISABLENODEREUSE=1"),
                "MSBuild node reuse not disabled: {build}"
            );
        }

        #[test]
        fn stub_dotnet_build_is_hermetic_against_parent_folders() {
            // The throwaway project lives under the shared temp
            // directory, and MSBuild/host folder searches walk up
            // from it: a `Directory.Build.props`/`.targets`/`.rsp`,
            // `Directory.Packages.props`, `.editorconfig`, or
            // `global.json` in a parent folder (another local
            // user's in a shared /tmp, or the user's own above a
            // redirected temp dir) must not change how the script
            // compiles, pin a different SDK, or run build logic.
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            let build = stub.build_contents();
            for arg in [
                "-noautoresponse",
                "ImportDirectoryBuildProps=false",
                "ImportDirectoryBuildTargets=false",
                "ImportDirectoryPackagesProps=false",
            ] {
                assert!(build.contains(arg), "build missing {arg}: {build}");
            }
            assert!(
                build.contains("globaljson={\"sdk\":{\"version\":\"8.0.404\"}}"),
                "probed SDK not pinned in global.json: {build}"
            );
            assert!(
                build.contains("dirprops=yes"),
                "stop-search Directory.Build.props missing: {build}"
            );
            assert!(
                build.contains("editorconfig=root=true"),
                "stop-search .editorconfig missing: {build}"
            );
            // Restore must be hermetic too: the project's own
            // `nuget.config` clears sources/fallback folders
            // inherited from parent folders (a parent config could
            // redirect restore to another source, break it, or
            // point the package cache at a shared/poisoned folder),
            // and the cache environment points inside the
            // throwaway project. The one source re-added after the
            // clear is the stock feed, mapped to just the known
            // targeting-pack ids a target older than the SDK
            // needs downloaded.
            assert!(
                build.contains("nugetconfig=")
                    && build.contains(
                        "<packageSources><clear/>\
                         <addkey=\"nuget.org\"\
                         value=\"https://api.nuget.org/v3/index.json\"/>\
                         </packageSources>"
                    )
                    && build.contains("<fallbackPackageFolders><clear/></fallbackPackageFolders>")
                    && build.contains("<auditSources><clear/></auditSources>")
                    && build.contains(
                        "<packageSourceMapping><clear/>\
                         <packageSourcekey=\"nuget.org\">\
                         <packagepattern=\"Microsoft.NETCore.App.Ref\"/>\
                         <packagepattern=\"Microsoft.WindowsDesktop.App.Ref\"/>\
                         <packagepattern=\"Microsoft.NETCore.App.Host.*\"/>\
                         </packageSource></packageSourceMapping>"
                    ),
                "nuget.config does not clear inherited sources: {build}"
            );
            assert!(
                build.contains("openrecorder-csharp-")
                    && build.contains("/.nuget-packages")
                    && build.contains("/.nuget-http-cache"),
                "NuGet caches not redirected into the temp project: {build}"
            );
        }

        #[test]
        fn stub_dotnet_build_spew_is_capped_not_written_to_temp_dir() {
            // Build output used to land in an uncapped `build.log`
            // file in the temp project: a spewing build (broken
            // SDK, chatty source generator) could fill the temp
            // filesystem for the whole 5-minute build bound, even
            // though only the head and tail are ever read back.
            // The output must be drained with a cap instead, and
            // the diagnostic must still be reported.
            let stub = StubDotnet::new("build-spew");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(
                out,
                RunCSharpOutcome::CompileError("Line 3: ; expected".to_string())
            );
            let build = stub.build_contents();
            let size: u64 = build
                .lines()
                .find_map(|l| l.strip_prefix("buildlog="))
                .map(|s| s.trim().parse().unwrap_or(u64::MAX))
                .expect("build log size recorded");
            assert!(
                size < 1024 * 1024,
                "spewing build wrote {size} bytes into the temp dir: {build}"
            );
        }

        #[test]
        fn stub_dotnet_build_spew_before_error_still_reports_line() {
            // A script can make the build spew megabytes before the
            // diagnostic that matters (a `#warning` per line, a
            // chatty source generator): the inline diagnostic and
            // its failure-summary repeat both sit past the captured
            // output cap. Keeping only the head of the build output
            // discarded both, and the user got a bare "build failed
            // (exit 1)" with no line or message for their code.
            let _stub = StubDotnet::new("build-spew-before-error");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(
                out,
                RunCSharpOutcome::CompileError("Line 3: ; expected".to_string())
            );
        }

        #[test]
        fn stub_dotnet_probe_and_build_do_not_consume_stdin() {
            // Only the run phase needs the terminal stdin
            // (`Console.ReadLine`). The probe and build children
            // inherited it too, so a wrapper/broken SDK that reads
            // stdin ate keystrokes meant for the user (or the
            // script) before the script even started.
            let stub = StubDotnet::new("stdin-check");
            // Point fd 0 at a pipe full of identical lines for the
            // duration (restored on drop); identical lines keep
            // the run-phase assertion true even if a parallel
            // test's child happens to share the fd.
            struct StdinPipe {
                saved: i32,
                read_end: i32,
                write_end: i32,
            }
            impl Drop for StdinPipe {
                fn drop(&mut self) {
                    // SAFETY: restoring the fd saved in the test.
                    unsafe {
                        libc::dup2(self.saved, 0);
                        libc::close(self.saved);
                        libc::close(self.read_end);
                        libc::close(self.write_end);
                    }
                }
            }
            let mut fds = [0i32; 2];
            // SAFETY: pipe/dup/dup2/write on fds owned by the test.
            let _stdin = unsafe {
                assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
                let lines = "secret\n".repeat(100);
                assert_eq!(
                    libc::write(fds[1], lines.as_ptr() as *const _, lines.len()),
                    lines.len() as isize
                );
                let saved = libc::dup(0);
                assert!(saved >= 0);
                assert_eq!(libc::dup2(fds[0], 0), 0);
                StdinPipe {
                    saved,
                    read_end: fds[0],
                    write_end: fds[1],
                }
            };
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            let marker = stub.marker_contents();
            let build = stub.build_contents();
            assert!(
                marker.contains("probe-stdin=\n"),
                "probe consumed stdin: {marker}"
            );
            assert!(
                build.contains("build-stdin=\n"),
                "build consumed stdin: {build}"
            );
            assert!(
                marker.contains("run-stdin=secret"),
                "run phase lost inherited stdin: {marker}"
            );
        }

        #[test]
        fn stub_dotnet_signal_exit_maps_to_minus_one() {
            // A script killed by a signal has no exit code; the
            // outcome reports -1 rather than a fabricated code.
            let _stub = StubDotnet::new("signal");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            match out {
                RunCSharpOutcome::NonZeroExit(code, _) => assert_eq!(code, -1),
                other => panic!("expected NonZeroExit(-1, ..), got {other:?}"),
            }
        }

        #[test]
        fn missing_dotnet_reports_dotnet_missing() {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _guard = EnvGuard::set(DOTNET_ENV_VAR, "/nonexistent/dotnet-for-test");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::DotnetMissing);
        }
    }
}
