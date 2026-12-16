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
//!   extra `.mcr` beyond the first, duplicate launcher entry,
//!   non-UTF-8 name). Nothing dropped is ever silently swallowed, and
//!   a drop with no openable `.mcr` never touches the document — the
//!   dirty-document prompt only runs when a file will actually open.
//! - Windows delivery: `DragAcceptFiles` + a `WM_DROPFILES` window-proc
//!   subclass on the Slint/winit window, queueing path batches for the
//!   shell tick to drain (same marshalling shape as second-instance
//!   `ShowMe`). The message filter is opened for the drop messages so
//!   drops still land when the app runs elevated and Explorer does not
//!   (UIPI would otherwise swallow them silently — exactly the
//!   restart-as-admin case this app supports).
//! - Linux/X11 + macOS delivery: winit 0.30 already implements the OS
//!   side (XDND with `text/uri-list` parsing on X11,
//!   `NSDraggingDestination` + `registerForDraggedTypes` on macOS) and
//!   emits one `WindowEvent::DroppedFile` per path, but the Slint 1.18
//!   winit backend discards those events in its dispatch match. The
//!   `unstable-winit-030` `on_winit_window_event` filter runs before
//!   that match, so non-Windows builds queue each dropped path from
//!   the filter instead. Windows keeps `WM_DROPFILES` only — arming
//!   the filter there too would deliver every drop twice (winit has
//!   its own Windows drop handler).
//!
//! Residuals (documented, not faked): Wayland-native sessions get no
//! delivery — winit 0.30.13's Wayland backend has no data-device
//! drag-and-drop at all (it never emits `DroppedFile`), so a drop
//! there still does nothing; XWayland windows go through XDND above.
//! Text/URL drops (including into text fields) are likewise not
//! delivered anywhere: winit's events carry files only, and Windows
//! would need an OLE `IDropTarget` rather than `WM_DROPFILES`. The
//! planning logic is platform-independent so those deliveries can
//! plug into the same queue when they land.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Batches of dropped paths waiting for the shell tick. One batch per
/// OS drop gesture, in drop order.
pub type DropQueue = Arc<Mutex<Vec<Vec<PathBuf>>>>;

pub fn new_drop_queue() -> DropQueue {
    Arc::new(Mutex::new(Vec::new()))
}

/// Bound one gesture / the queue so a pathological drop cannot queue
/// unbounded work for the tick. Excess is dropped at the OS boundary;
/// 256 files is far past any real macro drop.
const MAX_PATHS_PER_DROP: usize = 256;
#[cfg(windows)]
const MAX_QUEUED_BATCHES: usize = 16;

/// Queue one dropped path as its own batch (the winit delivery shape:
/// one `DroppedFile` event per path, no end-of-gesture signal).
/// Bounded by total queued paths, not batch count, so a large
/// multi-file drop is not truncated at `MAX_QUEUED_BATCHES` files.
#[cfg(not(windows))]
fn queue_dropped_path(queue: &DropQueue, path: PathBuf) {
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    if q.iter().map(Vec::len).sum::<usize>() < MAX_PATHS_PER_DROP {
        q.push(vec![path]);
    }
}

/// Take every queued drop batch (oldest first), coalesced into ONE
/// batch. The winit delivery queues one batch per path with no
/// gesture boundary, and the shell tick drains every ~50 ms, so
/// everything queued between ticks is one gesture in practice (two
/// human drops cannot land inside one tick). Coalescing is also the
/// safer main-window semantics if that ever raced: the first macro
/// opens and the rest are named in a notice, instead of a second
/// batch silently opening over the first.
pub fn drain_drops(queue: &DropQueue) -> Vec<Vec<PathBuf>> {
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    let batches = std::mem::take(&mut *q);
    let paths: Vec<PathBuf> = batches.into_iter().flatten().collect();
    if paths.is_empty() {
        Vec::new()
    } else {
        vec![paths]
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
/// box. `None` = the path is an openable `.mcr` candidate.
fn reject_reason(path: &Path) -> Option<String> {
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
    if path.to_str().is_none() {
        // The document layer is String-pathed (like the file picker,
        // which reports this instead of mangling to U+FFFD).
        return Some(format!(
            "{} has a name that cannot be represented and was not opened.",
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
        Ok(md) if md.is_file() => None,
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
    let mut plan = MainDropPlan::default();
    for path in paths {
        if let Some(reason) = reject_reason(path) {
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

pub fn plan_launcher_drop(paths: &[PathBuf], existing: &[String]) -> LauncherDropPlan {
    let mut plan = LauncherDropPlan::default();
    for path in paths {
        if let Some(reason) = reject_reason(path) {
            plan.notices.push(reason);
            continue;
        }
        // `reject_reason` already ensured UTF-8.
        let spelling = path.to_str().unwrap_or_default();
        let duplicate = existing.iter().any(|e| same_path_spelling(e, spelling))
            || plan
                .add
                .iter()
                .any(|p| same_path_spelling(p.to_str().unwrap_or_default(), spelling));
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
/// of an existing entry is a distinct entry the user asked for.
fn same_path_spelling(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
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
    #[cfg(windows)]
    {
        win::try_install(window, queue)
    }
    #[cfg(not(windows))]
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor};
        if !window.has_winit_window() {
            // Native window not created yet (or a non-winit backend,
            // which has no drop delivery — retrying each tick is a
            // cheap flag check and self-heals if the window appears).
            return false;
        }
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
}

/// The dropped path carried by a winit window event, if any.
/// `HoveredFile`/`HoveredFileCancelled` deliberately map to `None`:
/// there is no hover affordance to drive, and acting before the drop
/// lands would open files the user may still drag away.
#[cfg(not(windows))]
fn dropped_path_from_event(event: &slint::winit_030::winit::event::WindowEvent) -> Option<PathBuf> {
    use slint::winit_030::winit::event::WindowEvent;
    match event {
        WindowEvent::DroppedFile(path) => Some(path.clone()),
        _ => None,
    }
}

#[cfg(windows)]
mod win {
    use super::{DropQueue, MAX_PATHS_PER_DROP, MAX_QUEUED_BATCHES};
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
            let paths = unsafe { query_dropped_paths(wparam as HDROP) };
            if !paths.is_empty() {
                let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() < MAX_QUEUED_BATCHES {
                    q.push(paths);
                }
            }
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

    /// Extract every path from an `HDROP`, finishing it exactly once
    /// even when a query fails mid-list.
    unsafe fn query_dropped_paths(hdrop: HDROP) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        // SAFETY: caller owns `hdrop`; `0xFFFF_FFFF` asks for the
        // count, then each index for its length (excluding the NUL)
        // and contents, per DragQueryFileW's contract.
        unsafe {
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, std::ptr::null_mut(), 0)
                .min(MAX_PATHS_PER_DROP as u32);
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
        paths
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

    #[test]
    fn launcher_drop_adds_all_new_mcr_and_reports_dupes_and_junk() {
        let dir = temp_dir("launcher");
        let a = dir.join("a.mcr");
        let b = dir.join("b.mcr");
        let txt = dir.join("c.txt");
        for p in [&a, &b, &txt] {
            fs::write(p, "COMMENT : x\n").unwrap();
        }
        let existing = vec![a.to_str().unwrap().to_string()];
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
        queue.lock().unwrap().push(vec![PathBuf::from("a.mcr")]);
        queue
            .lock()
            .unwrap()
            .push(vec![PathBuf::from("b.mcr"), PathBuf::from("c.txt")]);
        let drained = drain_drops(&queue);
        assert_eq!(
            drained,
            vec![vec![
                PathBuf::from("a.mcr"),
                PathBuf::from("b.mcr"),
                PathBuf::from("c.txt")
            ]]
        );
        assert!(drain_drops(&queue).is_empty());
    }

    #[cfg(not(windows))]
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

    #[cfg(not(windows))]
    #[test]
    fn queued_drop_paths_are_bounded_by_total_not_batches() {
        // A drop larger than the Windows batch bound still queues in
        // full (per-path batches), up to the total-path bound.
        let queue = new_drop_queue();
        for i in 0..MAX_PATHS_PER_DROP + 10 {
            queue_dropped_path(&queue, PathBuf::from(format!("f{i}.mcr")));
        }
        let drained = drain_drops(&queue);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].len(), MAX_PATHS_PER_DROP);
        assert_eq!(drained[0][0], PathBuf::from("f0.mcr"));
    }
}
