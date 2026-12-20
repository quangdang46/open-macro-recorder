//! OS file drag-and-drop onto the main window and the launcher.
//!
//! Audit finding (2026-12-16): dropping a `.mcr` file from the OS file
//! manager onto either window silently did nothing. The reference only
//! sets `AllowDrop` on the command `ListView` for its internal row
//! `ItemDrag` (no form-level file drop), and Slint 1.18's winit backend
//! never forwards the OS drop events (`HoveredFile`/`DroppedFile`) to
//! its `DropArea` element, so there was no path at all. Users reasonably
//! expect "drag a macro onto the recorder to open it" / "onto the
//! launcher to add it", and a silent no-op reads as a hang or a lost
//! file.
//!
//! What this module does:
//! - Pure drop planning ([`plan_main_drop`]/[`plan_launcher_drop`]):
//!   which path (if any) opens, which paths are added, and a human
//!   notice for EVERY path that is not acted on (folder, non-`.mcr`,
//!   extra `.mcr` beyond the first, duplicate launcher entry). A
//!   non-UTF-8 name is taken verbatim by both windows, like the
//!   argv/Open-picker paths — the launcher entry store is
//!   `PathBuf`-typed. Nothing dropped is ever silently swallowed
//!   (paths past the queue bound are counted and named in a
//!   notice, like the open-documents queue), and a drop with no
//!   openable `.mcr` never touches the document — the
//!   dirty-document prompt only runs when a file will actually open.
//! - Delivery on every platform goes through the winit event filter:
//!   winit 0.30 already implements the OS side (XDND with
//!   `text/uri-list` parsing on X11, `NSDraggingDestination` +
//!   `registerForDraggedTypes` on macOS, an OLE `IDropTarget` taking
//!   `CF_HDROP` on Windows) and emits one `WindowEvent::DroppedFile`
//!   per path, but the Slint 1.18 winit backend discards those events
//!   in its dispatch match. The `unstable-winit-030`
//!   `on_winit_window_event` filter runs before that match, so each
//!   dropped path is queued from the filter instead.
//! - Windows additionally arms `DragAcceptFiles` + a `WM_DROPFILES`
//!   window-proc subclass, queueing path batches for the shell tick
//!   to drain (same marshalling shape as second-instance `ShowMe`),
//!   with the message filter opened for the drop messages. That path
//!   is NOT redundant: winit registers its OLE `IDropTarget` by
//!   default, and an OLE target takes precedence over
//!   `WM_DROPFILES` for a same-integrity-level drag, so Explorer
//!   drops arrive as winit `DroppedFile` events and never as
//!   `WM_DROPFILES` (the earlier `WM_DROPFILES`-only wiring therefore
//!   delivered nothing for an ordinary drop). The subclass remains
//!   for the elevated case — OLE drag-and-drop does not cross
//!   integrity levels, while `WM_DROPFILES` can once the message
//!   filter is opened (exactly the restart-as-admin case this app
//!   supports). If a shell ever delivers one gesture through both
//!   routes, [`drain_drops`] de-duplicates identical paths within
//!   the coalesced batch, so nothing opens or is noticed twice.
//!
//! Residuals (documented, not faked; audited against the pinned
//! winit 0.30.13 / Slint 1.18.1 sources 2026-12-17):
//! - Wayland sessions get no file-drop delivery at all — winit
//!   0.30.13's Wayland backend has no `wl_data_device`
//!   drag-and-drop (it never emits `DroppedFile`), and winit picks
//!   the Wayland backend whenever `WAYLAND_DISPLAY` is set, so this
//!   covers ordinary Wayland+XWayland desktops too, not only
//!   XWayland-less ones; only a window actually running on the X11
//!   backend (real X11 session, or `WAYLAND_DISPLAY` unset so the
//!   window lands on XWayland) receives XDND drops. A hand-rolled
//!   `wl_data_device` client on winit's connection was judged out
//!   of scope for a small slice: seat/offer/action negotiation plus
//!   pipe reads dispatched from the shell tick, with no compositor
//!   here to verify against, risks breaking Wayland input for
//!   every user to gain one gesture. Instead
//!   [`try_install_file_drop`] detects a Wayland window handle and
//!   logs the limitation once (with the XWayland workaround), so
//!   the dead gesture is discoverable rather than silent. No UI
//!   affordance promises otherwise: there is no drop-zone element
//!   or "drop here" text anywhere, `HoveredFile` drives no
//!   highlight, and the compositor shows a no-drop cursor because
//!   no data device is offered.
//! - Text/URL drops (including into text fields) are not delivered
//!   anywhere, and no small slice can add them: winit's
//!   `WindowEvent` carries files only (no text/URL variant), and
//!   each platform's registration is winit-owned and file-only —
//!   X11 XDND accepts only `text/uri-list` (anything else is
//!   answered `XdndStatus` Rejected, so the cursor honestly shows
//!   no-drop), macOS registers only the legacy filenames pasteboard
//!   type, and the Windows OLE target queries only `CF_HDROP`
//!   (text drags get `DROPEFFECT_NONE`). Delivering text would mean
//!   replacing the toolkit's drop target/delegate per platform
//!   (own OLE `IDropTarget`, swizzled `NSDraggingDestination`, own
//!   XDND selection handling winit does not expose) plus a product
//!   decision about what a window-level text/URL drop should do —
//!   there is no defined action to plug a parser into, so no
//!   `text/uri-list` parser is shipped as dead code. The planning
//!   logic is platform-independent so those deliveries can plug
//!   into the same queue when they land.
//! - One X11 caveat inside winit's own `text/uri-list` parsing: a
//!   list containing a non-`file://` URI, a `file://host/` URI, a
//!   `#` comment line, or a path that no longer exists fails the
//!   whole parse, yet winit still answers the drop Accepted — so
//!   that mixed drop is silently swallowed with a copy cursor and
//!   no event reaches this module to notice. Pure local-file drops
//!   (the file-manager case) are unaffected.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Batches of dropped paths waiting for the shell tick. One batch per
/// OS drop gesture, in drop order, plus a count of paths turned away
/// at the queue bound so the tick can name them in a notice instead
/// of silently swallowing part of a large drop.
#[derive(Clone, Default)]
pub struct DropQueue {
    inner: Arc<Mutex<DropQueueInner>>,
}

#[derive(Default)]
struct DropQueueInner {
    batches: Vec<Vec<PathBuf>>,
    /// Unique paths refused because the queue was already at
    /// [`MAX_PATHS_PER_DROP`] (plus any the Windows query itself had
    /// to truncate). Reset by [`drain_drops`].
    overflow: usize,
}

pub fn new_drop_queue() -> DropQueue {
    DropQueue::default()
}

/// Bound one gesture / the queue so a pathological drop cannot queue
/// unbounded work for the tick; 256 files is far past any real macro
/// drop. Paths past the bound are counted in the queue's overflow
/// and surfaced by [`overflow_notice`] — never silently dropped.
const MAX_PATHS_PER_DROP: usize = 256;

/// Queue one dropped path as its own batch (the winit delivery shape:
/// one `DroppedFile` event per path, no end-of-gesture signal).
/// Bounded by total queued paths, not batch count.
fn queue_dropped_path(queue: &DropQueue, path: PathBuf) {
    queue_dropped_batch(queue, vec![path], 0);
}

/// Queue one gesture's paths under the total-path bound.
/// `already_overflow` counts paths the delivery route itself could
/// not even hand over (the Windows `HDROP` query cap). A path that
/// is already queued is a double delivery of one dropped file (see
/// [`drain_drops`]), not a new file: it neither consumes queue room
/// nor counts as overflow, so the duplicate route cannot inflate
/// the notice or crowd out real paths behind it.
fn queue_dropped_batch(queue: &DropQueue, paths: Vec<PathBuf>, already_overflow: usize) {
    let mut q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
    q.overflow = q.overflow.saturating_add(already_overflow);
    let mut accepted: Vec<PathBuf> = Vec::new();
    for path in paths {
        let already_queued =
            q.batches.iter().flatten().any(|p| p == &path) || accepted.contains(&path);
        if already_queued {
            continue;
        }
        let queued: usize = q.batches.iter().map(Vec::len).sum::<usize>() + accepted.len();
        if queued < MAX_PATHS_PER_DROP {
            accepted.push(path);
        } else {
            q.overflow = q.overflow.saturating_add(1);
        }
    }
    if !accepted.is_empty() {
        q.batches.push(accepted);
    }
}

/// Notice naming the paths a drop lost to the queue bound, for the
/// caller to show alongside the plan notices. `None` when nothing
/// overflowed.
pub fn overflow_notice(overflow: usize) -> Option<String> {
    (overflow > 0).then(|| {
        format!(
            "\u{2026}and {overflow} more dropped item(s) were not acted on \
             because too many files were dropped at once."
        )
    })
}

/// One coalesced drop for the shell tick: the paths to plan, plus
/// how many further dropped paths the queue bound turned away
/// (surface via [`overflow_notice`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DrainedDrop {
    pub paths: Vec<PathBuf>,
    pub overflow: usize,
}

/// Take every queued drop batch (oldest first), coalesced into ONE
/// batch. The winit delivery queues one batch per path with no
/// gesture boundary, and the shell tick drains every ~50 ms, so
/// everything queued between ticks is one gesture in practice (two
/// human drops cannot land inside one tick). Coalescing is also the
/// safer main-window semantics if that ever raced: the first macro
/// opens and the rest are named in a notice, instead of a second
/// batch silently opening over the first.
///
/// Identical paths are de-duplicated (first occurrence wins, order
/// preserved): on Windows one gesture can in principle arrive
/// through both the winit OLE target and the `WM_DROPFILES`
/// subclass, and the same file listed twice in one gesture is one
/// dropped file, not two — without this the duplicate would draw a
/// spurious "only the first dropped macro opens" / "already in the
/// launcher" notice for a file that was in fact acted on.
pub fn drain_drops(queue: &DropQueue) -> Vec<DrainedDrop> {
    let mut q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
    let batches = std::mem::take(&mut q.batches);
    let overflow = std::mem::take(&mut q.overflow);
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in batches.into_iter().flatten() {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if paths.is_empty() && overflow == 0 {
        Vec::new()
    } else {
        vec![DrainedDrop { paths, overflow }]
    }
}

/// True for a `.mcr` file name, extension compared case-insensitively
/// (`MACRO.MCR` from a Windows share opens like `macro.mcr`). A bare
/// `.mcr` dotfile has no extension in `Path` terms and is rejected,
/// matching the open dialog's `*.mcr` filter.
pub fn is_mcr_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mcr"))
}

/// Why one dropped path will not be acted on, phrased for the notice
/// box. `None` = the path is an openable `.mcr` candidate. The
/// readability probe is injected so the unreadable-file branch is
/// testable even where the test process could read through
/// permission bits (e.g. running as root); production passes a real
/// `File::open`.
fn reject_reason_with(
    path: &Path,
    probe_readable: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Option<String> {
    if path.is_dir() {
        return Some(format!(
            "{} is a folder; drop a .mcr file instead.",
            path.display()
        ));
    }
    if !is_mcr_path(path) {
        return Some(format!(
            "{} is not a .mcr macro file and was not opened.",
            path.display()
        ));
    }
    // A `.mcr` that vanished between the OS event and the tick (or a
    // broken symlink / unreadable parent) must not claim the single
    // "open" slot and block a later, real macro in the same batch —
    // name it and let planning continue. Non-regular files (FIFO,
    // device, socket) are rejected for the same reason and because
    // reading one could block the UI thread indefinitely.
    match path.metadata() {
        // Existing but unreadable (permission bits, an exclusive
        // lock held by another program, a stale network mount)
        // must not claim the open slot either: the load would fail
        // and a later, readable macro in the same batch would be
        // turned away with "only the first dropped macro opens"
        // even though nothing opened. Probe with a real open —
        // permission bits alone are not the ground truth (ACLs,
        // capabilities) — and name it like a missing file.
        Ok(md) if md.is_file() => match probe_readable(path) {
            Ok(()) => None,
            Err(_) => Some(format!(
                "{} could not be read and was not opened.",
                path.display()
            )),
        },
        Ok(_) => Some(format!(
            "{} is not a regular file and was not opened.",
            path.display()
        )),
        Err(_) => Some(format!(
            "{} could not be found and was not opened.",
            path.display()
        )),
    }
}

/// Main-window drop plan: open the FIRST openable `.mcr`; every other
/// dropped path gets a notice (extra macros are named, never silently
/// ignored, and never opened over the first).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MainDropPlan {
    pub open: Option<PathBuf>,
    pub notices: Vec<String>,
}

pub fn plan_main_drop(paths: &[PathBuf]) -> MainDropPlan {
    plan_main_drop_with(paths, &mut |p| std::fs::File::open(p).map(drop))
}

fn plan_main_drop_with(
    paths: &[PathBuf],
    probe_readable: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> MainDropPlan {
    let mut plan = MainDropPlan::default();
    for path in paths {
        if let Some(reason) = reject_reason_with(path, probe_readable) {
            plan.notices.push(reason);
        } else if plan.open.is_none() {
            plan.open = Some(path.clone());
        } else {
            plan.notices.push(format!(
                "{} was not opened; only the first dropped macro opens.",
                path.display()
            ));
        }
    }
    plan
}

/// Launcher drop plan: add EVERY openable `.mcr` that is not already a
/// launcher entry (or repeated within the same drop); everything else
/// gets a notice.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LauncherDropPlan {
    pub add: Vec<PathBuf>,
    pub notices: Vec<String>,
}

pub fn plan_launcher_drop(paths: &[PathBuf], existing: &[PathBuf]) -> LauncherDropPlan {
    plan_launcher_drop_with(paths, existing, &mut |p| std::fs::File::open(p).map(drop))
}

fn plan_launcher_drop_with(
    paths: &[PathBuf],
    existing: &[PathBuf],
    probe_readable: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> LauncherDropPlan {
    let mut plan = LauncherDropPlan::default();
    for path in paths {
        if let Some(reason) = reject_reason_with(path, probe_readable) {
            plan.notices.push(reason);
            continue;
        }
        let duplicate = existing.iter().any(|e| same_path_spelling(e, path))
            || plan.add.iter().any(|p| same_path_spelling(p, path));
        if duplicate {
            plan.notices.push(format!(
                "{} is already in the launcher and was not added again.",
                path.display()
            ));
        } else {
            plan.add.push(path.clone());
        }
    }
    plan
}

/// Path-spelling equality for duplicate detection. Windows file names
/// are case-insensitive, so `C:\Macros\A.mcr` duplicates
/// `c:\macros\a.MCR` there; elsewhere the comparison is exact. This is
/// deliberately spelling-only (no canonicalisation): a symlinked alias
/// of an existing entry is a distinct entry the user asked for. The
/// comparison is on the verbatim `OsStr` spelling, so two names that
/// differ only in non-UTF-8 bytes (identical lossy display) are NOT
/// duplicates of each other; the Windows case fold applies only when
/// both spellings are UTF-8 (a lossy fold could merge distinct
/// unpaired-surrogate names).
fn same_path_spelling(a: &Path, b: &Path) -> bool {
    if a.as_os_str() == b.as_os_str() {
        return true;
    }
    if cfg!(windows) {
        if let (Some(a), Some(b)) = (a.to_str(), b.to_str()) {
            return a.eq_ignore_ascii_case(b);
        }
    }
    false
}

/// Join notices into one message-box body, capping the list so a
/// 200-file drop cannot produce an unbounded dialog. The count of
/// omitted notices is stated, not swallowed.
pub fn notices_text(notices: &[String]) -> String {
    const MAX_SHOWN: usize = 8;
    let mut text = notices
        .iter()
        .take(MAX_SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if notices.len() > MAX_SHOWN {
        text.push_str(&format!(
            "\n…and {} more dropped item(s) were not acted on.",
            notices.len() - MAX_SHOWN
        ));
    }
    text
}

/// Try to arm OS file-drop delivery on `window`, queueing batches into
/// `queue`. Returns `true` when armed; `false` while the native
/// window does not exist yet, so the shell tick can retry like the
/// strip chrome. Idempotent: the tick may call this every frame.
pub fn try_install_file_drop(window: &slint::Window, queue: &DropQueue) -> bool {
    // The winit filter is armed on Windows too: winit's OLE
    // `IDropTarget` pre-empts `WM_DROPFILES` for a
    // same-integrity-level drag, so without the filter an ordinary
    // Explorer drop would be delivered to winit and discarded by
    // Slint (see the module docs). The `WM_DROPFILES` subclass
    // below stays as the elevated-process fallback, and
    // `drain_drops` de-duplicates if both ever fire.
    let filter_armed = arm_winit_filter(window, queue);
    #[cfg(windows)]
    {
        let _ = filter_armed;
        win::try_install(window, queue)
    }
    #[cfg(not(windows))]
    {
        filter_armed
    }
}

/// Arm the winit event filter that queues `DroppedFile` paths.
/// Returns `false` while the native window does not exist yet.
fn arm_winit_filter(window: &slint::Window, queue: &DropQueue) -> bool {
    use slint::winit_030::{EventResult, WinitWindowAccessor};
    if !window.has_winit_window() {
        // Native window not created yet (or a non-winit backend,
        // which has no drop delivery — retrying each tick is a
        // cheap flag check and self-heals if the window appears).
        return false;
    }
    warn_once_if_drop_undeliverable(window);
    // The backend has ONE event-filter slot per window; this
    // module owns it (nothing else in the app registers one).
    // Re-registering every tick replaces the filter with an
    // equivalent stateless closure over the same queue, which is
    // harmless and also re-arms after window recreation. Every
    // event propagates: Slint ignores `DroppedFile` itself, and
    // swallowing anything else would break input handling.
    let queue = queue.clone();
    window.on_winit_window_event(move |_window, event| {
        if let Some(path) = dropped_path_from_event(event) {
            queue_dropped_path(&queue, path);
        }
        EventResult::Propagate
    });
    true
}

/// Why OS file drops can never reach `handle`, if the window kind
/// rules delivery out entirely. Only Wayland qualifies: winit
/// 0.30.13's Wayland backend implements no `wl_data_device`
/// drag-and-drop, so no `DroppedFile` event is ever emitted there
/// (see the module docs). Every other handle kind either delivers
/// through winit or is not a desktop window this module arms.
fn drop_undeliverable_reason(handle: raw_window_handle::RawWindowHandle) -> Option<&'static str> {
    match handle {
        raw_window_handle::RawWindowHandle::Wayland(_) => Some(
            "openrecorder: warning: file drag-and-drop is unavailable in this \
             Wayland session (the windowing toolkit implements no Wayland \
             data-device drag-and-drop); open macros through the file dialog \
             instead, or launch with WAYLAND_DISPLAY unset to run on XWayland, \
             where file drops work",
        ),
        _ => None,
    }
}

/// Log [`drop_undeliverable_reason`] once per process, so a drop
/// gesture that can never land is discoverable in the log instead
/// of a silent no-op. The filter is still armed (harmless, and it
/// self-heals if the window is recreated on a delivering backend).
fn warn_once_if_drop_undeliverable(window: &slint::Window) {
    use raw_window_handle::HasWindowHandle;
    let handle = window.window_handle();
    let Ok(rwh) = handle.window_handle() else {
        return;
    };
    if let Some(reason) = drop_undeliverable_reason(rwh.as_raw()) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| openrecorder_engine::err_line!("{reason}"));
    }
}

/// The dropped path carried by a winit window event, if any.
/// `HoveredFile`/`HoveredFileCancelled` deliberately map to `None`:
/// there is no hover affordance to drive, and acting before the drop
/// lands would open files the user may still drag away.
fn dropped_path_from_event(event: &slint::winit_030::winit::event::WindowEvent) -> Option<PathBuf> {
    use slint::winit_030::winit::event::WindowEvent;
    match event {
        WindowEvent::DroppedFile(path) => Some(path.clone()),
        _ => None,
    }
}

#[cfg(windows)]
mod win {
    use super::{queue_dropped_batch, DropQueue};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, ChangeWindowMessageFilterEx, DefWindowProcW, GetWindowLongPtrW,
        SetWindowLongPtrW, GWLP_WNDPROC, MSGFLT_ALLOW, WM_COPYDATA, WM_DROPFILES, WM_NCDESTROY,
    };

    /// `WM_COPYGLOBALDATA` — not exported by windows-sys; required
    /// alongside `WM_DROPFILES`/`WM_COPYDATA` for drops into an
    /// elevated window (Microsoft's documented trio).
    const WM_COPYGLOBALDATA: u32 = 0x0049;

    struct Subclass {
        prev_proc: isize,
        queue: DropQueue,
    }

    fn registry() -> &'static Mutex<HashMap<isize, Subclass>> {
        static REGISTRY: OnceLock<Mutex<HashMap<isize, Subclass>>> = OnceLock::new();
        REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub fn try_install(window: &slint::Window, queue: &DropQueue) -> bool {
        let handle = window.window_handle();
        let Ok(rwh) = handle.window_handle() else {
            return false;
        };
        let RawWindowHandle::Win32(win) = rwh.as_raw() else {
            return true;
        };
        let hwnd = win.hwnd.get() as HWND;
        let key = hwnd as isize;
        {
            let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
            if reg.contains_key(&key) {
                return true;
            }
        }
        // SAFETY: `hwnd` is the live winit window on the UI thread
        // (the shell tick), the same thread that pumps its messages,
        // so subclassing here cannot race message dispatch.
        unsafe {
            let prev = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            if prev == 0 {
                return false;
            }
            if prev == drop_wnd_proc as *const () as isize {
                return true;
            }
            // Register BEFORE swapping the proc so a drop delivered
            // immediately after the swap always finds its queue.
            registry().lock().unwrap_or_else(|e| e.into_inner()).insert(
                key,
                Subclass {
                    prev_proc: prev,
                    queue: queue.clone(),
                },
            );
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, drop_wnd_proc as *const () as isize);
            DragAcceptFiles(hwnd, 1);
            // Elevated app + non-elevated Explorer: UIPI blocks the
            // drop messages unless the window opts in. Best-effort —
            // failure just keeps the non-elevated behaviour.
            for msg in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
                ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, std::ptr::null_mut());
            }
        }
        true
    }

    unsafe extern "system" fn drop_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // Clone what we need and drop the registry lock before any
        // call that can re-enter message dispatch (the previous proc
        // may run a modal loop that delivers another drop).
        let entry = {
            let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
            reg.get(&(hwnd as isize))
                .map(|s| (s.prev_proc, s.queue.clone()))
        };
        let Some((prev_proc, queue)) = entry else {
            // SAFETY: unknown window (registry entry already removed
            // on WM_NCDESTROY) — default handling is the only safe
            // forward left.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        };
        if msg == WM_DROPFILES {
            // SAFETY: wparam is the HDROP the shell handed us; it is
            // ours to finish exactly once.
            let (paths, truncated) = unsafe { query_dropped_paths(wparam as HDROP) };
            queue_dropped_batch(&queue, paths, truncated);
            return 0;
        }
        // SAFETY: `prev_proc` is the winit proc captured at install;
        // forwarding every non-drop message verbatim keeps winit's
        // behaviour (close, resize, input) untouched.
        let result = unsafe {
            CallWindowProcW(
                std::mem::transmute::<isize, windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC>(
                    prev_proc,
                ),
                hwnd,
                msg,
                wparam,
                lparam,
            )
        };
        if msg == WM_NCDESTROY {
            // The HWND is gone after this message; forget it so a
            // recycled HWND value can never inherit a stale queue.
            registry()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(hwnd as isize));
        }
        result
    }

    /// Cap on paths extracted from one `HDROP`. Far above the queue
    /// bound so the queue — not the query — decides what overflows
    /// (and can de-duplicate a double-delivered gesture before
    /// counting); anything past this is reported as truncated
    /// overflow rather than vanishing.
    const MAX_QUERIED_PATHS_PER_DROP: u32 = 4096;

    /// Extract every path from an `HDROP`, finishing it exactly once
    /// even when a query fails mid-list. Returns the paths plus how
    /// many further entries the query cap truncated.
    unsafe fn query_dropped_paths(hdrop: HDROP) -> (Vec<PathBuf>, usize) {
        let mut paths = Vec::new();
        let mut truncated = 0usize;
        // SAFETY: caller owns `hdrop`; `0xFFFF_FFFF` asks for the
        // count, then each index for its length (excluding the NUL)
        // and contents, per DragQueryFileW's contract.
        unsafe {
            let total = DragQueryFileW(hdrop, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
            let count = total.min(MAX_QUERIED_PATHS_PER_DROP);
            truncated = (total - count) as usize;
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let copied = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
                if copied == 0 {
                    continue;
                }
                buf.truncate(copied as usize);
                paths.push(PathBuf::from(OsString::from_wide(&buf)));
            }
            DragFinish(hdrop);
        }
        (paths, truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omr-file-drop-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn main_drop_opens_first_mcr_and_names_everything_else() {
        let dir = temp_dir("main-multi");
        let a = dir.join("a.mcr");
        let b = dir.join("B.MCR");
        let txt = dir.join("notes.txt");
        for p in [&a, &b, &txt] {
            fs::write(p, "COMMENT : x\n").unwrap();
        }
        let plan = plan_main_drop(&[txt.clone(), a.clone(), b.clone(), dir.clone()]);
        assert_eq!(plan.open, Some(a));
        assert_eq!(plan.notices.len(), 3, "{:?}", plan.notices);
        assert!(plan.notices[0].contains("not a .mcr"), "{:?}", plan.notices);
        assert!(
            plan.notices[1].contains("only the first"),
            "{:?}",
            plan.notices
        );
        assert!(plan.notices[2].contains("folder"), "{:?}", plan.notices);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_drop_without_mcr_opens_nothing() {
        // The dirty-document guard keys off `open`: a junk drop must
        // never prompt to discard unsaved changes.
        let dir = temp_dir("main-junk");
        let txt = dir.join("readme.md");
        fs::write(&txt, "hi").unwrap();
        let plan = plan_main_drop(&[txt, dir.clone()]);
        assert_eq!(plan.open, None);
        assert_eq!(plan.notices.len(), 2);
        assert_eq!(plan_main_drop(&[]), MainDropPlan::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_drop_missing_mcr_does_not_block_a_later_real_one() {
        // Deleted between the OS event and the tick drain: the
        // missing macro is named and the next one still opens,
        // instead of the missing path claiming the open slot.
        let dir = temp_dir("main-missing");
        let missing = dir.join("gone.mcr");
        let real = dir.join("real.mcr");
        fs::write(&real, "COMMENT : x\n").unwrap();
        let plan = plan_main_drop(&[missing, real.clone()]);
        assert_eq!(plan.open, Some(real));
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("could not be found"),
            "{:?}",
            plan.notices
        );
        // The launcher likewise never adds a path that is not there.
        let plan = plan_launcher_drop(&[dir.join("gone.mcr")], &[]);
        assert!(plan.add.is_empty());
        assert_eq!(plan.notices.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_mcr_does_not_block_a_later_readable_one() {
        // An existing but unreadable macro (permissions, exclusive
        // lock) used to claim the single open slot: the load failed
        // and the readable macro behind it was turned away even
        // though nothing had opened. The probe is injected because
        // a test process running as root reads through mode bits.
        let dir = temp_dir("main-unreadable");
        let locked = dir.join("locked.mcr");
        let real = dir.join("real.mcr");
        for p in [&locked, &real] {
            fs::write(p, "COMMENT : x\n").unwrap();
        }
        let mut probe = |p: &Path| {
            if p == locked {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                Ok(())
            }
        };
        let plan = plan_main_drop_with(&[locked.clone(), real.clone()], &mut probe);
        assert_eq!(plan.open, Some(real.clone()));
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("could not be read"),
            "{:?}",
            plan.notices
        );
        // The launcher likewise never adds an unreadable path.
        let plan = plan_launcher_drop_with(&[locked.clone(), real.clone()], &[], &mut probe);
        assert_eq!(plan.add, vec![real]);
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn main_drop_rejects_non_regular_mcr() {
        // A socket/FIFO named *.mcr must never reach the reader
        // (reading a FIFO would block the UI thread).
        let dir = temp_dir("main-socket");
        let sock = dir.join("pipe.mcr");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let plan = plan_main_drop(&[sock]);
        assert_eq!(plan.open, None);
        assert!(
            plan.notices[0].contains("not a regular file"),
            "{:?}",
            plan.notices
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A non-UTF-8 `.mcr` name (legal on Unix) is taken verbatim by
    /// BOTH windows — the main document layer and the launcher entry
    /// store are `PathBuf`-typed, like the argv/Open-picker paths.
    /// Two names differing only in the non-UTF-8 byte share one lossy
    /// display spelling but are distinct files: neither dedups
    /// against the other, while an exact repeat (or an existing
    /// entry with the same verbatim spelling) still does.
    #[cfg(unix)]
    #[test]
    fn non_utf8_drop_is_verbatim_on_main_and_launcher() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("non-utf8");
        let bad = dir.join(std::ffi::OsString::from_vec(b"bad-\xff-name.mcr".to_vec()));
        let twin = dir.join(std::ffi::OsString::from_vec(b"bad-\xfe-name.mcr".to_vec()));
        assert_eq!(bad.to_string_lossy(), twin.to_string_lossy());
        fs::write(&bad, "COMMENT : x\n").unwrap();
        fs::write(&twin, "COMMENT : y\n").unwrap();

        let plan = plan_main_drop(std::slice::from_ref(&bad));
        assert_eq!(plan.open, Some(bad.clone()));
        assert!(plan.notices.is_empty(), "{:?}", plan.notices);

        // Both twins add; the exact repeat of `bad` dedups.
        let plan = plan_launcher_drop(&[bad.clone(), twin.clone(), bad.clone()], &[]);
        assert_eq!(plan.add, vec![bad.clone(), twin.clone()]);
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("already in the launcher"),
            "{:?}",
            plan.notices
        );

        // An existing verbatim entry dedups only its exact spelling.
        let plan = plan_launcher_drop(&[bad.clone(), twin.clone()], &[bad.clone()]);
        assert_eq!(plan.add, vec![twin]);
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_drop_adds_all_new_mcr_and_reports_dupes_and_junk() {
        let dir = temp_dir("launcher");
        let a = dir.join("a.mcr");
        let b = dir.join("b.mcr");
        let txt = dir.join("c.txt");
        for p in [&a, &b, &txt] {
            fs::write(p, "COMMENT : x\n").unwrap();
        }
        let existing = vec![a.clone()];
        // a: already an entry; b: new (twice in one drop); txt + dir: junk.
        let plan = plan_launcher_drop(
            &[a.clone(), b.clone(), b.clone(), txt, dir.clone()],
            &existing,
        );
        assert_eq!(plan.add, vec![b]);
        assert_eq!(plan.notices.len(), 4, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("already in the launcher"),
            "{:?}",
            plan.notices
        );
        assert!(
            plan.notices[1].contains("already in the launcher"),
            "{:?}",
            plan.notices
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcr_extension_is_case_insensitive_and_needs_a_stem() {
        assert!(is_mcr_path(Path::new("x.mcr")));
        assert!(is_mcr_path(Path::new("x.MCR")));
        assert!(is_mcr_path(Path::new("x.tar.McR")));
        assert!(!is_mcr_path(Path::new("x.mcr.txt")));
        assert!(!is_mcr_path(Path::new("mcr")));
        assert!(!is_mcr_path(Path::new(".mcr")));
    }

    #[test]
    fn notices_text_caps_the_list_but_states_the_omitted_count() {
        let notices: Vec<String> = (0..11).map(|i| format!("n{i}")).collect();
        let text = notices_text(&notices);
        assert!(text.contains("n7"));
        assert!(!text.contains("n8\n"));
        assert!(text.contains("3 more"), "{text}");
        assert_eq!(notices_text(&[]), "");
    }

    #[test]
    fn drop_queue_drains_coalesced_in_order_and_empties() {
        // Per-path batches (winit delivery) and per-gesture batches
        // (Windows) queued between ticks drain as ONE batch, order
        // preserved, so a multi-file drop plans as one gesture.
        let queue = new_drop_queue();
        queue_dropped_batch(&queue, vec![PathBuf::from("a.mcr")], 0);
        queue_dropped_batch(
            &queue,
            vec![PathBuf::from("b.mcr"), PathBuf::from("c.txt")],
            0,
        );
        let drained = drain_drops(&queue);
        assert_eq!(
            drained,
            vec![DrainedDrop {
                paths: vec![
                    PathBuf::from("a.mcr"),
                    PathBuf::from("b.mcr"),
                    PathBuf::from("c.txt")
                ],
                overflow: 0,
            }]
        );
        assert!(drain_drops(&queue).is_empty());
    }

    #[test]
    fn winit_drop_events_queue_only_dropped_files() {
        use slint::winit_030::winit::event::WindowEvent;
        let dropped = WindowEvent::DroppedFile(PathBuf::from("/tmp/x.mcr"));
        assert_eq!(
            dropped_path_from_event(&dropped),
            Some(PathBuf::from("/tmp/x.mcr"))
        );
        // Hover/cancel must never queue: the user may drag away.
        let hovered = WindowEvent::HoveredFile(PathBuf::from("/tmp/x.mcr"));
        assert_eq!(dropped_path_from_event(&hovered), None);
        assert_eq!(
            dropped_path_from_event(&WindowEvent::HoveredFileCancelled),
            None
        );
        assert_eq!(dropped_path_from_event(&WindowEvent::CloseRequested), None);
    }

    #[test]
    fn queued_drop_paths_are_bounded_by_total_not_batches() {
        // A large multi-file drop queues in full (per-path batches),
        // up to the total-path bound; the rest is counted overflow.
        let queue = new_drop_queue();
        for i in 0..MAX_PATHS_PER_DROP + 10 {
            queue_dropped_path(&queue, PathBuf::from(format!("f{i}.mcr")));
        }
        let drained = drain_drops(&queue);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].paths.len(), MAX_PATHS_PER_DROP);
        assert_eq!(drained[0].paths[0], PathBuf::from("f0.mcr"));
        assert_eq!(drained[0].overflow, 10);
    }

    #[test]
    fn drop_past_the_queue_bound_is_counted_not_silently_swallowed() {
        // Every dropped path must be accounted for — queued, or
        // reported as overflow for a notice — never silently
        // truncated at the bound (a 266-file drop onto the launcher
        // used to add 256 entries and say nothing about the rest).
        let queue = new_drop_queue();
        for i in 0..MAX_PATHS_PER_DROP + 10 {
            queue_dropped_path(&queue, PathBuf::from(format!("f{i}.mcr")));
        }
        // A double-delivered duplicate of an already-queued path is
        // not a new file: it must not inflate the overflow count.
        queue_dropped_path(&queue, PathBuf::from("f0.mcr"));
        let drained = drain_drops(&queue);
        assert_eq!(drained.len(), 1);
        assert_eq!(
            drained[0].paths.len() + drained[0].overflow,
            MAX_PATHS_PER_DROP + 10
        );
        assert_eq!(drained[0].overflow, 10);
        let notice = overflow_notice(drained[0].overflow).expect("overflow must be named");
        assert!(notice.contains("10 more"), "{notice}");
        assert_eq!(overflow_notice(0), None);
        // Overflow resets with the drain: the next gesture starts clean.
        assert!(drain_drops(&queue).is_empty());

        // The batch route (Windows `WM_DROPFILES`) accounts the same
        // way, including paths its query cap truncated.
        let queue = new_drop_queue();
        let batch: Vec<PathBuf> = (0..MAX_PATHS_PER_DROP + 4)
            .map(|i| PathBuf::from(format!("g{i}.mcr")))
            .collect();
        queue_dropped_batch(&queue, batch, 3);
        let drained = drain_drops(&queue);
        assert_eq!(drained[0].paths.len(), MAX_PATHS_PER_DROP);
        assert_eq!(drained[0].overflow, 7);
    }

    #[test]
    fn drain_deduplicates_double_delivered_paths() {
        // One Windows gesture arriving through both the winit OLE
        // target (per-path batches) and the `WM_DROPFILES` subclass
        // (one batch) must plan as one drop of each file, in
        // first-seen order — not as duplicates drawing spurious
        // "only the first" / "already in the launcher" notices.
        let queue = new_drop_queue();
        queue_dropped_path(&queue, PathBuf::from("a.mcr"));
        queue_dropped_path(&queue, PathBuf::from("b.mcr"));
        queue_dropped_batch(
            &queue,
            vec![PathBuf::from("a.mcr"), PathBuf::from("b.mcr")],
            0,
        );
        assert_eq!(
            drain_drops(&queue),
            vec![DrainedDrop {
                paths: vec![PathBuf::from("a.mcr"), PathBuf::from("b.mcr")],
                overflow: 0,
            }]
        );
    }

    #[test]
    fn only_wayland_windows_are_drop_undeliverable() {
        // Pins the audited toolkit limit: winit 0.30.13's Wayland
        // backend has no data-device drag-and-drop, so a Wayland
        // window can never receive a file drop and must warn once;
        // X11 (XDND) and AppKit (NSDraggingDestination) windows
        // deliver through the winit filter and must not warn.
        use raw_window_handle::{
            AppKitWindowHandle, RawWindowHandle, WaylandWindowHandle, XcbWindowHandle,
        };
        use std::num::NonZeroU32;
        use std::ptr::NonNull;
        let wayland = RawWindowHandle::Wayland(WaylandWindowHandle::new(NonNull::dangling()));
        let reason = drop_undeliverable_reason(wayland).expect("Wayland must warn");
        assert!(reason.contains("Wayland"), "{reason}");
        assert!(reason.contains("WAYLAND_DISPLAY"), "{reason}");
        let xcb = RawWindowHandle::Xcb(XcbWindowHandle::new(NonZeroU32::new(1).unwrap()));
        assert_eq!(drop_undeliverable_reason(xcb), None);
        let appkit = RawWindowHandle::AppKit(AppKitWindowHandle::new(NonNull::dangling()));
        assert_eq!(drop_undeliverable_reason(appkit), None);
    }
}
