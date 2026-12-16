//! macOS Dock-click restore for the launcher hidden to the tray.
//!
//! The launcher hides its window to the menu-bar tray icon on
//! minimise / start-minimised, but it keeps a regular Dock icon.
//! Clicking that Dock icon is the canonical macOS restore path —
//! AppKit asks the application delegate
//! `applicationShouldHandleReopen:hasVisibleWindows:` — yet neither
//! winit 0.30 (its `WinitApplicationDelegate` implements only
//! `applicationDidFinishLaunching:` / `applicationWillTerminate:`)
//! nor Slint forwards the event, and winit does not allow replacing
//! its delegate. Without a handler the click merely activates the
//! app: no window appears, and the only restore paths left are the
//! tray icon and a second-instance launch.
//!
//! [`install_dock_reopen_handler`] therefore adds the delegate
//! method to winit's delegate class at runtime — the same technique
//! `i-slint-backend-winit` itself uses to inject
//! `applicationShouldAutomaticallyLocalizeKeyEquivalents:` into that
//! class. The method only queues the request (see
//! [`take_pending_dock_reopen`]); the launcher tick drains it into
//! the same `show_window` path as the tray "Show" item. It returns
//! `NO` so AppKit's default reopen behaviour (deminiaturise / bring
//! visible windows front) still runs for the states it already
//! handles — the queued request only adds the hidden-to-tray
//! restore AppKit cannot do on its own. If a future winit
//! implements the method itself, installation detects the existing
//! method and leaves it alone.
//!
//! On non-macOS platforms this module is just the queue, so the
//! coalescing logic stays unit-testable everywhere. Real Dock
//! delivery still needs a real Mac to verify (DOC-20); nothing here
//! claims otherwise.

use std::sync::atomic::{AtomicBool, Ordering};

/// A Dock reopen waiting for the launcher tick. Coalesced: several
/// clicks before one tick are one restore.
static PENDING: AtomicBool = AtomicBool::new(false);

/// Queue one Dock reopen request. Called from the AppKit delegate
/// method on the main thread; safe from any thread.
pub fn queue_dock_reopen() {
    PENDING.store(true, Ordering::Relaxed);
}

/// Take the queued Dock reopen request, if any. The launcher tick
/// calls this every iteration and restores the window exactly like
/// the tray "Show" item when it returns `true`.
pub fn take_pending_dock_reopen() -> bool {
    PENDING.swap(false, Ordering::Relaxed)
}

/// Install the `applicationShouldHandleReopen:hasVisibleWindows:`
/// delegate method on winit's application-delegate class.
/// Idempotent and retryable: the class only exists once the Slint
/// backend has created the event loop, so callers should call this
/// at startup and again from the tick until it returns `true`.
/// No-op (returning `true`) off macOS.
pub fn install_dock_reopen_handler() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::install()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::atomic::{AtomicBool, Ordering};

    use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
    use objc2::sel;

    /// Set once the method is in place (ours or a future winit's),
    /// so the per-tick retry stops touching the runtime.
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    /// `applicationShouldHandleReopen:hasVisibleWindows:` — queue
    /// the restore for the launcher tick and return `NO` so AppKit
    /// still performs its default reopen behaviour (deminiaturise,
    /// bring visible windows front) for the states it handles.
    unsafe extern "C-unwind" fn should_handle_reopen(
        _this: *mut AnyObject,
        _cmd: Sel,
        _app: *mut AnyObject,
        _has_visible_windows: Bool,
    ) -> Bool {
        super::queue_dock_reopen();
        Bool::NO
    }

    pub fn install() -> bool {
        if INSTALLED.load(Ordering::Relaxed) {
            return true;
        }
        let sel = sel!(applicationShouldHandleReopen:hasVisibleWindows:);
        // The class is registered when winit creates its event
        // loop; before that there is nothing to add the method to
        // and the caller retries from the tick.
        let Some(cls) = AnyClass::get(c"WinitApplicationDelegate") else {
            return false;
        };
        if cls.instance_method(sel).is_some() {
            // A future winit implements reopen itself; do not fight
            // it for the method. (Its handling would need wiring
            // into the tick instead — revisit on the winit upgrade.)
            openrecorder_engine::err_line!(
                "openrecorder-launcher: winit delegate already handles Dock reopen; \
                 not installing the fallback handler"
            );
            INSTALLED.store(true, Ordering::Relaxed);
            return true;
        }
        // SAFETY: `cls` is the live winit delegate class, the
        // selector is absent (checked above), and the IMP matches
        // the delegate method's signature
        // `BOOL (NSApplication *, BOOL)` — type encoding `B@:@B`.
        // Adding a method to a class is the documented runtime
        // operation Slint itself uses on this same class.
        let added = unsafe {
            objc2::ffi::class_addMethod(
                (cls as *const AnyClass).cast_mut(),
                sel,
                core::mem::transmute::<
                    unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool,
                    Imp,
                >(should_handle_reopen),
                c"B@:@B".as_ptr(),
            )
        };
        if added.as_bool() {
            INSTALLED.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_reopen_requests_coalesce_until_taken() {
        // Drain anything a sibling test queued; the queue is a
        // process-global, so this test owns it end to end.
        let _ = take_pending_dock_reopen();
        assert!(!take_pending_dock_reopen());
        queue_dock_reopen();
        queue_dock_reopen();
        assert!(take_pending_dock_reopen());
        assert!(!take_pending_dock_reopen());
    }

    #[test]
    fn launcher_bin_installs_and_drains_dock_reopen() {
        // The handler is useless unwired: the launcher must install
        // it (startup + tick retry, since winit's delegate class
        // only exists after the event loop is created) and drain
        // the queue into the tray-Show restore path. Guard the
        // wiring at source level like the other a11y/source guards;
        // real Dock delivery is DOC-20.
        let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/bin/openrecorder-launcher.rs");
        let text = std::fs::read_to_string(bin).unwrap();
        assert!(
            text.contains("install_dock_reopen_handler"),
            "launcher bin never installs the Dock reopen handler"
        );
        assert!(
            text.contains("take_pending_dock_reopen"),
            "launcher tick never drains Dock reopen requests"
        );
    }
}
