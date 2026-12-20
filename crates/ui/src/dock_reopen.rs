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
//! `YES`: per AppKit's contract for this delegate method, `YES`
//! lets NSApplication perform its normal reopen handling
//! (deminiaturise / bring visible windows front) while `NO` tells
//! it to do nothing at all. The queued request only adds the
//! hidden-to-tray restore AppKit cannot do on its own — returning
//! `NO` would additionally suppress the default handling for the
//! states the queue cannot cover, e.g. a modal dialog already up
//! (the tick's restore is gated while a dialog is open, so the
//! Dock click would bring nothing front). This is not a
//! document-based app, so the default handling has no untitled
//! document to create when no window is visible. If a future winit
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

/// Value the delegate method returns to AppKit: `true` (`YES`)
/// runs NSApplication's normal reopen handling (deminiaturise /
/// bring visible windows front) in addition to the queued
/// hidden-to-tray restore; `false` (`NO`) would suppress that
/// default handling entirely. Kept outside the macOS module so
/// the contract stays unit-testable everywhere.
#[cfg(any(target_os = "macos", test))]
const fn appkit_should_handle_reopen() -> bool {
    true
}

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
    /// the restore for the launcher tick and return `YES` so
    /// AppKit still performs its default reopen behaviour
    /// (deminiaturise, bring visible windows front) for the
    /// states it handles; `NO` would tell it to do nothing.
    unsafe extern "C-unwind" fn should_handle_reopen(
        _this: *mut AnyObject,
        _cmd: Sel,
        _app: *mut AnyObject,
        _has_visible_windows: Bool,
    ) -> Bool {
        super::queue_dock_reopen();
        Bool::new(super::appkit_should_handle_reopen())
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
    fn reopen_returns_yes_so_appkit_default_still_runs() {
        // AppKit contract: returning YES from
        // `applicationShouldHandleReopen:hasVisibleWindows:` lets
        // NSApplication do its normal reopen handling
        // (deminiaturise / bring visible windows — including a
        // modal dialog the tick's gated restore cannot surface —
        // front); NO tells it to do nothing. The queued request
        // only adds the hidden-to-tray restore on top.
        assert!(appkit_should_handle_reopen());
        // The macOS handler must actually return that value, not
        // a hard-coded opposite (source guard; the handler itself
        // only compiles on macOS).
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dock_reopen.rs");
        let text = std::fs::read_to_string(src).unwrap();
        assert!(
            text.contains(concat!(
                "Bool::new(super::appkit_should_",
                "handle_reopen())"
            )),
            "Dock reopen handler does not return the pinned YES value"
        );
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
