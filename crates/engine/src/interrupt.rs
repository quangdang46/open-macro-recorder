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
//! On Windows the console control handler runs on its own thread
//! already; it cleans up and returns `FALSE` so the default handler
//! still terminates the process (Ctrl+C/Ctrl+Break/close/logoff/
//! shutdown).
//!
//! `SIGKILL` cannot be handled by anyone; the Linux
//! `PR_SET_PDEATHSIG` on the `dotnet` child (see `csharp_runner`)
//! is the backstop for that case. `SIGQUIT` is deliberately left
//! alone so Ctrl+\ still produces a core dump for debugging.

use std::sync::{Arc, Mutex, Once, Weak};

/// How long cleanups may take before the watchdog force-exits.
const CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

type Cleanup = dyn Fn() + Send + Sync;

static CLEANUPS: Mutex<Vec<Weak<Cleanup>>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

/// Register a cleanup to run if the process is interrupted. The
/// caller keeps the returned `Arc` alive for as long as the cleanup
/// is relevant (e.g. in the playback engine's shared state); once
/// it is dropped the registration is dead and pruned. Registering
/// also installs the OS handler on first use.
pub fn register_cleanup(cleanup: Arc<Cleanup>) {
    install();
    let mut list = CLEANUPS.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|w| w.strong_count() > 0);
    list.push(Arc::downgrade(&cleanup));
}

/// Install the OS interrupt handler (idempotent). Called by
/// [`register_cleanup`] and by `csharp_runner` before it spawns a
/// child that must not outlive us.
pub fn install() {
    INSTALL.call_once(install_os_handler);
}

/// Run every live registered cleanup plus the `RUN CSHARP` child
/// kill/temp removal. Also called directly on the normal GUI-quit
/// path: `engine.stop()` only sets a flag the worker polls, so
/// without this a `RUN CSHARP` child could outlive a clean quit
/// exactly as it outlived a signal. The child goes first so a user script stops
/// injecting before we release whatever the macro held. Each
/// cleanup is panic-guarded: one bad cleanup must not skip the
/// rest on the way out.
pub fn run_cleanups() {
    let _ = std::panic::catch_unwind(crate::csharp_runner::interrupt_cleanup);
    let callbacks: Vec<Arc<Cleanup>> = {
        let mut list = CLEANUPS.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(Weak::upgrade).collect()
    };
    for cb in callbacks {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
    }
}

#[cfg(unix)]
fn install_os_handler() {
    // Self-pipe: the signal handler only writes one byte (the
    // signal number); all real work happens on the cleanup thread,
    // where locks and host calls are safe.
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain pipe into a stack array; both ends are then
    // owned by the handler (write) and the cleanup thread (read).
    // (pipe2 is Linux-only; macOS gets FD_CLOEXEC via fcntl so a
    // spawned child never inherits the self-pipe.)
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        // SAFETY: fcntl on the pipe ends just created.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    WRITE_FD.store(write_fd, std::sync::atomic::Ordering::SeqCst);

    std::thread::spawn(move || {
        let mut buf = [0u8; 1];
        loop {
            // SAFETY: read_fd is the pipe read end created above and
            // is never closed while the process lives.
            let n =
                unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n == 1 {
                let sig = buf[0] as i32;
                // Watchdog: if a cleanup wedges (lock held by the
                // interrupted thread), still die promptly with the
                // conventional status.
                std::thread::spawn(move || {
                    std::thread::sleep(CLEANUP_GRACE);
                    // SAFETY: _exit is async-signal-safe and this is
                    // the terminal path of an interrupted process.
                    unsafe { libc::_exit(128 + sig) };
                });
                run_cleanups();
                // SAFETY: as above; 128+signal matches the status
                // the default disposition would have reported.
                unsafe { libc::_exit(128 + sig) };
            } else if n < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            } else {
                return;
            }
        }
    });

    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: sigaction with a handler that only writes one
        // byte to the self-pipe (async-signal-safe). Installing via
        // sigaction also overrides an inherited SIG_IGN (background
        // shell jobs, nohup, some service managers), which
        // otherwise made Ctrl+C/SIGTERM silently do nothing during
        // a long DELAY.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

#[cfg(unix)]
static WRITE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    let fd = WRITE_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        let byte = sig as u8;
        // SAFETY: write(2) is async-signal-safe; one byte to the
        // self-pipe. A full pipe just means a cleanup is already
        // pending, so the result is ignored.
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

#[cfg(windows)]
fn install_os_handler() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: registers a plain extern "system" callback; it runs
    // on a fresh OS thread per console event, so taking locks and
    // calling host cleanup there is safe. A GUI (WinExe) process
    // with no console simply never receives these events — the
    // same limit the specified app has.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(on_console_ctrl), true);
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_console_ctrl(_ctrl_type: u32) -> windows::core::BOOL {
    // Watchdog, mirroring the Unix path: never let a wedged cleanup
    // turn Ctrl+C / console-close into a hang. CTRL_CLOSE/LOGOFF/
    // SHUTDOWN already impose a short OS deadline.
    std::thread::spawn(|| {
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
fn install_os_handler() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn registered_cleanup_runs_and_dead_ones_are_pruned() {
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
}
