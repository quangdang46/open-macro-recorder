//! Interrupt (SIGINT/SIGTERM/SIGHUP, Windows console Ctrl+C/close)
//! cleanup.
//!
//! Before this module the process installed no signal handler at all,
//! so an interrupt killed it with destructors never running:
//!
//! - a `RUN CSHARP` `dotnet` child kept running as an orphan (the
//!   user's script outliving the recorder that was told to stop) and
//!   its throwaway temp project leaked in `%TEMP%`/`/tmp`;
//! - keys/mouse buttons the macro was holding down, and the input
//!   block, were never released. X11 happens to reset XTEST state
//!   and grabs when the client connection closes, but Windows
//!   `SendInput`/`BlockInput` and macOS `CGEventPost` state is global
//!   and survives the injecting process — a stuck modifier/button.
//!
//! The handler itself does the minimum async-signal-safe work
//! (write the signal number to a self-pipe on Unix); a dedicated
//! thread runs the registered cleanups and then exits with
//! `128 + signal`, exactly the status the default disposition would
//! have produced, so shells/scripts see no behaviour change beyond
//! the cleanup. A watchdog thread force-exits after
//! [`CLEANUP_GRACE`] if a cleanup wedges on a lock held by the
//! interrupted thread — an interrupt must never turn into a hang.
//! A second interrupt while cleanup is already running force-exits
//! immediately instead of being swallowed until the watchdog: the
//! user insisting means stop now, cleanup or not. On Windows the
//! console control handler runs on its own thread already; it
//! cleans up and returns `FALSE` so the default handler still
//! terminates the process (Ctrl+C/Ctrl+Break/close/logoff/
//! shutdown), and a second console event force-exits the same way.
//!
//! `SIGKILL` cannot be handled by anyone; the Linux
//! `PR_SET_PDEATHSIG` on the `dotnet` child (see `csharp_runner`)
//! is the backstop for that case. `SIGQUIT` is deliberately left
//! alone so Ctrl+\ still produces a core dump for debugging.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// How long cleanups may take before the watchdog force-exits.
const CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

type Cleanup = dyn Fn() + Send + Sync;

static CLEANUPS: Mutex<Vec<Weak<Cleanup>>> = Mutex::new(Vec::new());
/// Serializes [`run_cleanups`] passes: the GUI-quit path and the
/// signal thread (or two Windows console events) must never execute
/// the same release concurrently, and a caller that arrives while a
/// pass is running waits for it, then runs a retry pass of its own.
static RUN_LOCK: Mutex<()> = Mutex::new(());
/// Set once signal-driven cleanup has started; a further interrupt
/// then force-exits instead of queueing behind a wedged cleanup.
/// Read from the Unix signal handler, so it must stay a plain
/// lock-free atomic.
static SIGNAL_CLEANUP_STARTED: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static INSTALL_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    /// Re-entrancy guard: a cleanup that itself calls
    /// [`run_cleanups`] must not recurse (or deadlock on
    /// [`RUN_LOCK`]); the outer pass already covers it.
    static IN_RUN_CLEANUPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Register a cleanup to run if the process is interrupted. The
/// caller keeps the returned `Arc` alive for as long as the cleanup
/// is relevant (e.g. in the playback engine's shared state); once
/// it is dropped the registration is dead and pruned. Registering
/// also installs the OS handler on first use.
pub fn register_cleanup(cleanup: Arc<Cleanup>) {
    install();
    let mut list = CLEANUPS.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|w| w.strong_count() > 0);
    // The same Arc registered twice would run its release twice in
    // one pass; registration is idempotent per cleanup identity.
    if list
        .iter()
        .filter_map(Weak::upgrade)
        .any(|live| Arc::ptr_eq(&live, &cleanup))
    {
        return;
    }
    list.push(Arc::downgrade(&cleanup));
}

/// Install the OS interrupt handler (idempotent). Called by
/// [`register_cleanup`] and by `csharp_runner` before it spawns a
/// child that must not outlive us. A failed install (pipe/thread/
/// console-handler refusal) is not latched: the next call retries,
/// instead of leaving the process handler-less for its whole life.
pub fn install() {
    if INSTALLED.load(Ordering::SeqCst) {
        return;
    }
    let _guard = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !INSTALLED.load(Ordering::SeqCst) && install_os_handler() {
        INSTALLED.store(true, Ordering::SeqCst);
    }
}

/// Run every live registered cleanup plus the `RUN CSHARP` child
/// kill/temp removal. Also called directly on the normal GUI-quit
/// path: `engine.stop()` only sets a flag the worker polls, so
/// without this a `RUN CSHARP` child could outlive a clean quit
/// exactly as it outlived a signal. The child goes first so a user script stops
/// injecting before we release whatever the macro held, and once
/// more at the end for a child spawned while the pass was running.
/// Each cleanup is panic-guarded: one bad cleanup must not skip the
/// rest on the way out. Passes are serialized (see [`RUN_LOCK`]),
/// a cleanup registered while a pass is running still runs in that
/// pass (the process exits right after it), and a re-entrant call
/// from inside a cleanup is a no-op. Sequential passes re-run the
/// cleanups on purpose: a release that faulted on the quit path is
/// retried on the signal path.
pub fn run_cleanups() {
    if IN_RUN_CLEANUPS.with(|in_run| in_run.replace(true)) {
        return;
    }
    // Reset the re-entrancy flag even if a cleanup panics past its
    // guard (the guards below make that unlikely, not impossible).
    struct ResetInRun;
    impl Drop for ResetInRun {
        fn drop(&mut self) {
            IN_RUN_CLEANUPS.with(|in_run| in_run.set(false));
        }
    }
    let _reset = ResetInRun;
    let _run_guard = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let _ = std::panic::catch_unwind(crate::csharp_runner::interrupt_cleanup);
    // Keep the Arcs of everything already run alive for the whole
    // pass so a freed-and-reused allocation cannot make a newly
    // registered cleanup look like one that already ran.
    let mut ran: Vec<Arc<Cleanup>> = Vec::new();
    // Bounded: a cleanup that registers a fresh cleanup every time
    // it runs must not keep the process alive forever.
    for _ in 0..8 {
        let callbacks: Vec<Arc<Cleanup>> = {
            let mut list = CLEANUPS.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|w| w.strong_count() > 0);
            list.iter()
                .filter_map(Weak::upgrade)
                .filter(|cb| !ran.iter().any(|done| Arc::ptr_eq(done, cb)))
                .collect()
        };
        if callbacks.is_empty() {
            break;
        }
        for cb in callbacks {
            ran.push(Arc::clone(&cb));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
        }
    }
    let _ = std::panic::catch_unwind(crate::csharp_runner::interrupt_cleanup);
}

#[cfg(unix)]
fn install_os_handler() -> bool {
    // Self-pipe: the signal handler only writes one byte (the
    // signal number); all real work happens on the cleanup thread,
    // where locks and host calls are safe.
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain pipe into a stack array; both ends are then
    // owned by the handler (write) and the cleanup thread (read).
    // (pipe2 is Linux-only; macOS gets FD_CLOEXEC via fcntl so a
    // spawned child never inherits the self-pipe.)
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return false;
    }
    for fd in fds {
        // SAFETY: fcntl on the pipe ends just created.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // The handler must never block on a full pipe (a signal spam
    // while cleanup is pending): a dropped byte just means a
    // cleanup is already queued.
    // SAFETY: fcntl on the write end just created.
    unsafe { libc::fcntl(write_fd, libc::F_SETFL, libc::O_NONBLOCK) };
    WRITE_FD.store(write_fd, Ordering::SeqCst);

    // Builder::spawn, not thread::spawn: a spawn failure must not
    // panic into whoever first registered a cleanup (engine
    // creation), and must leave the default dispositions in place
    // so a later install() can retry.
    let spawned = std::thread::Builder::new()
        .name("interrupt-cleanup".to_string())
        .spawn(move || {
            let mut buf = [0u8; 1];
            loop {
                // SAFETY: read_fd is the pipe read end created above
                // and is never closed while the process lives.
                let n = unsafe {
                    libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                };
                if n == 1 {
                    let sig = buf[0] as i32;
                    // From here a second interrupt force-exits in
                    // the handler instead of queueing behind us.
                    SIGNAL_CLEANUP_STARTED.store(true, Ordering::SeqCst);
                    // Watchdog: if a cleanup wedges (lock held by
                    // the interrupted thread), still die promptly
                    // with the conventional status. A failed
                    // watchdog spawn must not kill this thread:
                    // the handlers would stay installed with nobody
                    // reading the pipe, swallowing every later
                    // signal forever.
                    let _ = std::thread::Builder::new()
                        .name("interrupt-watchdog".to_string())
                        .spawn(move || {
                            std::thread::sleep(CLEANUP_GRACE);
                            // SAFETY: _exit is async-signal-safe and
                            // this is the terminal path of an
                            // interrupted process.
                            unsafe { libc::_exit(128 + sig) };
                        });
                    run_cleanups();
                    // SAFETY: as above; 128+signal matches the
                    // status the default disposition would have
                    // reported.
                    unsafe { libc::_exit(128 + sig) };
                } else if n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                } else {
                    // The self-pipe is broken (EOF/error): nobody
                    // will ever run cleanup for a signal again, so
                    // restore the default dispositions rather than
                    // swallow every future SIGINT/SIGTERM/SIGHUP
                    // and leave the process unkillable short of
                    // SIGKILL.
                    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                        // SAFETY: sigaction restoring SIG_DFL.
                        unsafe {
                            let mut action: libc::sigaction = std::mem::zeroed();
                            action.sa_sigaction = libc::SIG_DFL;
                            libc::sigemptyset(&mut action.sa_mask);
                            libc::sigaction(sig, &action, std::ptr::null_mut());
                        }
                    }
                    return;
                }
            }
        });
    if spawned.is_err() {
        WRITE_FD.store(-1, Ordering::SeqCst);
        // SAFETY: closing the pipe ends just created; no handler
        // was installed yet, so nothing can write to them.
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return false;
    }

    let mut any_installed = false;
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: sigaction with a handler that only writes one
        // byte to the self-pipe (async-signal-safe). Installing via
        // sigaction also overrides an inherited SIG_IGN (background
        // shell jobs, nohup, some service managers), which
        // otherwise made Ctrl+C/SIGTERM silently do nothing during
        // a long DELAY.
        let rc = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(sig, &action, std::ptr::null_mut())
        };
        any_installed |= rc == 0;
    }
    any_installed
}

#[cfg(unix)]
static WRITE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Second interrupt while cleanup is already running (possibly
    // wedged): the user is insisting — die now with the
    // conventional status instead of swallowing the signal until
    // the watchdog fires. Before cleanup starts the signal just
    // queues in the pipe, so an accidental double Ctrl+C (or
    // SIGHUP+SIGTERM from a closing terminal) cannot skip the
    // cleanup entirely.
    if SIGNAL_CLEANUP_STARTED.load(Ordering::SeqCst) {
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(128 + sig) };
    }
    let fd = WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = sig as u8;
        // SAFETY: write(2) is async-signal-safe; one byte to the
        // non-blocking self-pipe. A full pipe just means a cleanup
        // is already pending, so the result is ignored.
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

#[cfg(windows)]
fn install_os_handler() -> bool {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: registers a plain extern "system" callback; it runs
    // on a fresh OS thread per console event, so taking locks and
    // calling host cleanup there is safe. A GUI (WinExe) process
    // with no console simply never receives these events — the
    // same limit the specified app has.
    unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), true).is_ok() }
}

#[cfg(windows)]
unsafe extern "system" fn on_console_ctrl(_ctrl_type: u32) -> windows::core::BOOL {
    // A second console event while cleanup is already running
    // (possibly wedged) force-exits, mirroring the Unix second
    // signal: the user is insisting, do not queue behind it.
    if SIGNAL_CLEANUP_STARTED.swap(true, Ordering::SeqCst) {
        // SAFETY: terminal path of an interrupted process.
        unsafe { windows::Win32::System::Threading::ExitProcess(1) };
    }
    // Watchdog, mirroring the Unix path: never let a wedged cleanup
    // turn Ctrl+C / console-close into a hang. CTRL_CLOSE/LOGOFF/
    // SHUTDOWN already impose a short OS deadline. Builder::spawn
    // so a spawn failure cannot panic this handler thread before
    // cleanup runs.
    let _ = std::thread::Builder::new()
        .name("interrupt-watchdog".to_string())
        .spawn(|| {
            std::thread::sleep(CLEANUP_GRACE);
            // SAFETY: terminal path of an interrupted process.
            unsafe { windows::Win32::System::Threading::ExitProcess(1) };
        });
    run_cleanups();
    // FALSE: let the default handler terminate the process, as it
    // would have without us.
    windows::core::BOOL(0)
}

#[cfg(not(any(unix, windows)))]
fn install_os_handler() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// `CLEANUPS` is process-global, so tests that call
    /// `run_cleanups` must not run each other's callbacks.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn registered_cleanup_runs_and_dead_ones_are_pruned() {
        let _guard = test_guard();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_cb = Arc::clone(&ran);
        let keep: Arc<Cleanup> = Arc::new(move || ran_cb.store(true, Ordering::SeqCst));
        register_cleanup(Arc::clone(&keep));

        // A registration whose owner is gone must not run (and must
        // not keep the process from cleaning up the live ones).
        let dead_ran = Arc::new(AtomicBool::new(false));
        let dead_cb = Arc::clone(&dead_ran);
        let dead: Arc<Cleanup> = Arc::new(move || dead_cb.store(true, Ordering::SeqCst));
        register_cleanup(Arc::clone(&dead));
        drop(dead);

        run_cleanups();
        assert!(ran.load(Ordering::SeqCst), "live cleanup did not run");
        assert!(
            !dead_ran.load(Ordering::SeqCst),
            "dropped registration still ran"
        );
    }

    #[test]
    fn duplicate_registration_of_same_cleanup_runs_once() {
        let _guard = test_guard();
        let count = Arc::new(AtomicUsize::new(0));
        let count_cb = Arc::clone(&count);
        let keep: Arc<Cleanup> = Arc::new(move || {
            count_cb.fetch_add(1, Ordering::SeqCst);
        });
        register_cleanup(Arc::clone(&keep));
        register_cleanup(Arc::clone(&keep));
        run_cleanups();
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "same cleanup registered twice ran more than once in one pass"
        );
    }

    #[test]
    fn cleanup_registered_during_a_pass_still_runs_in_that_pass() {
        // Registration races the signal path: an engine created (and
        // registering its held-input release) while cleanups are
        // already running must not be skipped — the process exits
        // right after this pass.
        let _guard = test_guard();
        let late_ran = Arc::new(AtomicBool::new(false));
        let late_cb = Arc::clone(&late_ran);
        let late: Arc<Cleanup> = Arc::new(move || late_cb.store(true, Ordering::SeqCst));
        let late_slot = Arc::new(Mutex::new(Some(late)));
        let slot_cb = Arc::clone(&late_slot);
        let early: Arc<Cleanup> = Arc::new(move || {
            // Register a clone and keep the original in the slot:
            // registration stores only a Weak, so the owner must
            // keep the Arc alive (as real callers do).
            if let Some(late) = slot_cb.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                register_cleanup(Arc::clone(late));
            }
        });
        register_cleanup(Arc::clone(&early));
        run_cleanups();
        assert!(
            late_ran.load(Ordering::SeqCst),
            "cleanup registered during the pass was skipped"
        );
    }

    #[test]
    fn concurrent_run_cleanups_are_serialized() {
        // GUI-quit cleanup on the main thread can race the signal
        // cleanup thread (and Windows can deliver two console
        // events): the same release must never execute concurrently
        // with itself.
        let _guard = test_guard();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let (active_cb, max_cb) = (Arc::clone(&active), Arc::clone(&max_active));
        let keep: Arc<Cleanup> = Arc::new(move || {
            let now = active_cb.fetch_add(1, Ordering::SeqCst) + 1;
            max_cb.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(100));
            active_cb.fetch_sub(1, Ordering::SeqCst);
        });
        register_cleanup(Arc::clone(&keep));
        let a = std::thread::spawn(run_cleanups);
        let b = std::thread::spawn(run_cleanups);
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "cleanup executed concurrently with itself"
        );
    }

    #[test]
    fn reentrant_run_cleanups_does_not_recurse() {
        let _guard = test_guard();
        let count = Arc::new(AtomicUsize::new(0));
        let count_cb = Arc::clone(&count);
        let recursed = Arc::new(AtomicBool::new(false));
        let recursed_cb = Arc::clone(&recursed);
        let keep: Arc<Cleanup> = Arc::new(move || {
            count_cb.fetch_add(1, Ordering::SeqCst);
            if !recursed_cb.swap(true, Ordering::SeqCst) {
                run_cleanups();
            }
        });
        register_cleanup(Arc::clone(&keep));
        run_cleanups();
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "cleanup calling run_cleanups recursed into itself"
        );
    }

    #[test]
    fn panicking_cleanup_does_not_skip_the_rest() {
        let _guard = test_guard();
        let bad: Arc<Cleanup> = Arc::new(|| panic!("cleanup boom"));
        register_cleanup(Arc::clone(&bad));
        let ran = Arc::new(AtomicBool::new(false));
        let ran_cb = Arc::clone(&ran);
        let good: Arc<Cleanup> = Arc::new(move || ran_cb.store(true, Ordering::SeqCst));
        register_cleanup(Arc::clone(&good));
        run_cleanups();
        assert!(ran.load(Ordering::SeqCst), "panic skipped later cleanup");
    }

    /// Child-process half of
    /// `second_signal_during_cleanup_force_exits`: with the env
    /// markers set, register a cleanup that blocks (wedged on a
    /// lock, say), announce readiness, and wait to be signalled.
    /// Without them this is a no-op pass.
    #[cfg(unix)]
    #[test]
    fn interrupt_child_blocks_in_cleanup() {
        let (Ok(ready), Ok(started)) = (
            std::env::var("OMR_INTERRUPT_CHILD_READY"),
            std::env::var("OMR_INTERRUPT_CHILD_STARTED"),
        ) else {
            return;
        };
        let keep: Arc<Cleanup> = Arc::new(move || {
            let _ = std::fs::write(&started, b"started");
            std::thread::sleep(std::time::Duration::from_secs(30));
        });
        register_cleanup(Arc::clone(&keep));
        std::fs::write(&ready, b"ready").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
        // Keep the registration alive until the signal arrives.
        drop(keep);
    }

    #[cfg(unix)]
    #[test]
    fn second_signal_during_cleanup_force_exits() {
        // A second Ctrl+C while cleanup is wedged must force-exit
        // promptly, not be swallowed until the watchdog fires.
        let _guard = test_guard();
        let dir = std::env::temp_dir().join(format!("omr-interrupt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ready = dir.join("ready");
        let started = dir.join("started");
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "interrupt::tests::interrupt_child_blocks_in_cleanup",
                "--nocapture",
            ])
            .env("OMR_INTERRUPT_CHILD_READY", &ready)
            .env("OMR_INTERRUPT_CHILD_STARTED", &started)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let wait_file = |path: &std::path::Path| {
            for _ in 0..200 {
                if path.exists() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            false
        };
        let pid = child.id() as libc::pid_t;
        let mut exited = None;
        if wait_file(&ready) {
            // SAFETY: signalling our own just-spawned child.
            unsafe { libc::kill(pid, libc::SIGINT) };
            if wait_file(&started) {
                // Cleanup is now wedged inside the child; the second
                // signal must end it well before the 2s watchdog.
                unsafe { libc::kill(pid, libc::SIGINT) };
                for _ in 0..20 {
                    if let Some(status) = child.try_wait().unwrap() {
                        exited = Some(status);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
        if exited.is_none() {
            let _ = child.kill();
        }
        let status = exited.unwrap_or_else(|| child.wait().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            status.code(),
            Some(128 + libc::SIGINT),
            "second signal during wedged cleanup did not force-exit promptly (status {status})"
        );
    }
}
