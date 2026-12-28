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
//!   loadable `.mcr` (missing, unreadable, malformed, oversized)
//!   never touches the document — the dirty-document prompt only
//!   runs when a file will actually open, and an unloadable macro
//!   never blocks a loadable one behind it in the same drop.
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

use std::path::{Component, Path, PathBuf};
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
    /// The refused paths themselves (up to
    /// [`MAX_REMEMBERED_OVERFLOW_PATHS`]), so a gesture delivered
    /// through both routes does not count its turned-away paths
    /// twice — they are not in `batches`, so the queued-path
    /// de-duplication alone cannot recognise the re-delivery.
    /// Reset by [`drain_drops`].
    overflowed: Vec<PathBuf>,
}

pub fn new_drop_queue() -> DropQueue {
    DropQueue::default()
}

/// Bound one gesture / the queue so a pathological drop cannot queue
/// unbounded work for the tick; 256 files is far past any real macro
/// drop. Paths past the bound are counted in the queue's overflow
/// and surfaced by [`overflow_notice`] — never silently dropped.
const MAX_PATHS_PER_DROP: usize = 256;

/// Bound on remembered turned-away paths (see
/// [`DropQueueInner::overflowed`]): far past any real gesture, and
/// it keeps the queue's memory bounded while a drain is deferred
/// (a modal dialog holds the main window's drain, so repeated
/// drops could otherwise accumulate paths without limit). A
/// re-delivered path past this bound can still be counted twice —
/// that needs a single gesture of thousands of files delivered
/// through both routes at once.
const MAX_REMEMBERED_OVERFLOW_PATHS: usize = 4096;

/// Queue one dropped path as its own batch (the winit delivery shape:
/// one `DroppedFile` event per path, no end-of-gesture signal).
/// Bounded by total queued paths, not batch count.
fn queue_dropped_path(queue: &DropQueue, path: PathBuf) {
    queue_dropped_batch(queue, vec![path], 0);
}

/// Queue one gesture's paths under the total-path bound.
/// `already_overflow` counts paths the delivery route itself could
/// not even hand over (the Windows `HDROP` query cap). A path that
/// is already queued — or already turned away at the bound — is a
/// double delivery of one dropped file (see [`drain_drops`]), not
/// a new file: it neither consumes queue room nor counts as
/// overflow, so the duplicate route cannot inflate the notice or
/// crowd out real paths behind it. The comparison is
/// [`same_path_spelling`], so a `./a.mcr` re-delivery of `a.mcr`
/// (or a case variant on Windows) is the same dropped file too.
fn queue_dropped_batch(queue: &DropQueue, paths: Vec<PathBuf>, already_overflow: usize) {
    let mut q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
    q.overflow = q.overflow.saturating_add(already_overflow);
    let mut accepted: Vec<PathBuf> = Vec::new();
    for path in paths {
        let already_seen = q
            .batches
            .iter()
            .flatten()
            .chain(q.overflowed.iter())
            .any(|p| same_path_spelling(p, &path))
            || accepted.iter().any(|p| same_path_spelling(p, &path));
        if already_seen {
            continue;
        }
        let queued: usize = q.batches.iter().map(Vec::len).sum::<usize>() + accepted.len();
        if queued < MAX_PATHS_PER_DROP {
            accepted.push(path);
        } else {
            q.overflow = q.overflow.saturating_add(1);
            if q.overflowed.len() < MAX_REMEMBERED_OVERFLOW_PATHS {
                q.overflowed.push(path);
            }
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
/// Paths with the same spelling ([`same_path_spelling`]) are
/// de-duplicated (first occurrence wins, order preserved): on
/// Windows one gesture can in principle arrive
/// through both the winit OLE target and the `WM_DROPFILES`
/// subclass, and the same file listed twice in one gesture is one
/// dropped file, not two — without this the duplicate would draw a
/// spurious "only the first dropped macro opens" / "already in the
/// launcher" notice for a file that was in fact acted on.
pub fn drain_drops(queue: &DropQueue) -> Vec<DrainedDrop> {
    let mut q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
    let batches = std::mem::take(&mut q.batches);
    let overflow = std::mem::take(&mut q.overflow);
    q.overflowed.clear();
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in batches.into_iter().flatten() {
        if !paths.iter().any(|p| same_path_spelling(p, &path)) {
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

/// Why a main-window drop must be refused right now, if it must:
/// a drop is a gesture on this window, so unlike the programmatic
/// opens (ShowMe, Finder open-documents, file-watch reload — all
/// deferred, never refused) it is turned away with a notice while
/// a modal dialog disables the owner or transport is live. The
/// Welcome dialog counts on its own flag as well as through the
/// counted modal set it now joins (`pending_dialog_blocks`): the
/// flag is set before the count lands, and on X11 its modal
/// transient is just
/// a WM hint and XDND still delivers to the exposed owner, so
/// without this check the drop loaded behind Welcome and its
/// Record/recent choices could overwrite the dropped file (the
/// same harm the ShowMe/open-documents/file-watch Welcome
/// deferrals exist to prevent). A dialog refusal wins over
/// transport, matching the handler's historical check order.
pub fn main_drop_refusal(
    modal_dialog_blocks: bool,
    welcome_open: bool,
    transport_live: bool,
) -> Option<&'static str> {
    if modal_dialog_blocks || welcome_open {
        Some("Close the open dialog before dropping a macro file onto the main window.")
    } else if transport_live {
        Some("Stop playback/recording before dropping a macro file onto the main window.")
    } else {
        None
    }
}

/// Main-window drop plan: open the FIRST loadable `.mcr`; every other
/// dropped path gets a notice (extra macros are named, never silently
/// ignored, and never opened over the first).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MainDropPlan {
    pub open: Option<PathBuf>,
    pub notices: Vec<String>,
}

pub fn plan_main_drop(paths: &[PathBuf]) -> MainDropPlan {
    plan_main_drop_with(
        paths,
        &mut |p| std::fs::File::open(p).map(drop),
        &mut probe_macro_loadable,
    )
}

/// Would the main window's loader actually load this macro? The
/// same bounded read + parse `open_file` runs, so a malformed or
/// oversized file is known unloadable at plan time instead of
/// after the dirty-document prompt. The loader re-reads the file
/// when it opens it; a change in between still surfaces through
/// its own error path.
fn probe_macro_loadable(path: &Path) -> Result<(), String> {
    let text = openrecorder_engine::mcr::read_text_csharp_path(path).map_err(|e| e.to_string())?;
    openrecorder_engine::mcr::parse_commands(&text)
        .map(drop)
        .map_err(|e| e.to_string())
}

fn plan_main_drop_with(
    paths: &[PathBuf],
    probe_readable: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    probe_loadable: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> MainDropPlan {
    let mut plan = MainDropPlan::default();
    for path in paths {
        if let Some(reason) = reject_reason_with(path, probe_readable) {
            // Notices are bounded escaped lines from birth (see
            // [`notice_line`]), not only once a caller renders them
            // through [`notices_text`]: a crafted name must not be
            // able to forge a line in ANY message a notice is
            // spliced into. Rendering re-applies the same transform,
            // which is idempotent on an already-escaped line.
            plan.notices.push(notice_line(&reason));
        } else if plan.open.is_none() {
            // A readable but unloadable macro (malformed line, past
            // the size cap) must not claim the open slot either —
            // same reasoning as the missing/unreadable probes in
            // [`reject_reason_with`]: the dirty prompt would run,
            // the load would fail, and a loadable macro behind it
            // would be turned away even though nothing opened.
            // Name it with its load error and keep planning. Only
            // the would-be opener is probed; extras past it keep
            // the plain "only the first" notice without a read.
            match probe_loadable(path) {
                Ok(()) => plan.open = Some(path.clone()),
                Err(error) => plan.notices.push(notice_line(&format!(
                    "{} could not be loaded and was not opened: {error}",
                    path.display()
                ))),
            }
        } else {
            plan.notices.push(notice_line(&format!(
                "{} was not opened; only the first dropped macro opens.",
                path.display()
            )));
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
            // Bounded escaped line from birth, as in the main plan.
            plan.notices.push(notice_line(&reason));
            continue;
        }
        let duplicate = existing.iter().any(|e| same_path_spelling(e, path))
            || plan.add.iter().any(|p| same_path_spelling(p, path));
        if duplicate {
            plan.notices.push(notice_line(&format!(
                "{} is already in the launcher and was not added again.",
                path.display()
            )));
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
/// comparison is on verbatim `OsStr` components, so two names that
/// differ only in non-UTF-8 bytes (identical lossy display) are NOT
/// duplicates of each other; the Windows case fold applies only when
/// both spellings are UTF-8 (a lossy fold could merge distinct
/// unpaired-surrogate names).
fn same_path_spelling(a: &Path, b: &Path) -> bool {
    path_components_match(a, b, cfg!(windows))
}

/// Component-wise spelling equality. Not raw-spelling equality:
/// `dir//a.mcr`, `dir/./a.mcr`, `./a.mcr` and `dir/a.mcr`/`a.mcr`
/// are one file (the drop queue already de-duplicates the first
/// forms that way), so an existing entry stored under one spelling
/// must duplicate a drop under another. `..` components are kept —
/// they can cross a symlink, so they are not spelling noise. The
/// Windows case fold is per component, so a separator-style
/// difference cannot defeat it (`C:/Macros/A.mcr` duplicates
/// `c:\macros\a.MCR` there). Components otherwise compare verbatim
/// `OsStr` bytes, so the non-UTF-8 twins in the module docs stay
/// distinct, and the fold applies only when both components are
/// UTF-8 (a lossy fold could merge distinct unpaired-surrogate
/// names).
fn path_components_match(a: &Path, b: &Path, fold_ascii_case: bool) -> bool {
    let mut a = a.components().filter(|c| !matches!(c, Component::CurDir));
    let mut b = b.components().filter(|c| !matches!(c, Component::CurDir));
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                let (x, y) = (x.as_os_str(), y.as_os_str());
                if x == y {
                    continue;
                }
                let folded = fold_ascii_case
                    && matches!(
                        (x.to_str(), y.to_str()),
                        (Some(x), Some(y)) if x.eq_ignore_ascii_case(y)
                    );
                if !folded {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// How many dropped items one notice stands for. Callers append a
/// counted summary ([`overflow_notice`], or the open-documents
/// summary that arrives through the same notice list) after the
/// per-path notices; that one line stands for every item it counted,
/// not one. The match is on the exact summary wording, so a dropped
/// path whose name merely starts like a summary (its notice still
/// ends with the per-path reason) keeps its weight of one.
fn notice_item_count(notice: &str) -> usize {
    const SUMMARIES: [(&str, &str); 2] = [
        (
            "\u{2026}and ",
            " more dropped item(s) were not acted on because too many \
             files were dropped at once.",
        ),
        ("\u{2026}and ", " more document(s) were not opened."),
    ];
    for (prefix, suffix) in SUMMARIES {
        if let Some(count) = notice
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .and_then(|digits| digits.parse::<usize>().ok())
        {
            return count;
        }
    }
    1
}

/// Render one notice as a single bounded line: the shared
/// [`crate::dialog_text::bounded_display_line`] rendering, so a
/// crafted dropped name cannot forge extra notice lines, visually
/// reorder its own notice, or hand the message box an unbounded
/// body despite the list cap, and notices render exactly like
/// every other bounded dialog/log line.
fn notice_line(notice: &str) -> String {
    crate::dialog_text::bounded_display_line(notice)
}

/// Render a dropped/opened path for splicing into a multi-line
/// message (the load-error and not-found bodies, and the matching
/// log line): the same single bounded escaped line the drop notices
/// use, so a newline or control in the name cannot forge a message
/// or log line there either, and an extreme-length path cannot hand
/// the dialog an unbounded first line. An ordinary path renders
/// exactly as `path.display()`. The path itself is untouched — this
/// is display only, opening still uses the verbatim `PathBuf`.
pub fn path_notice_line(path: &Path) -> String {
    notice_line(&path.display().to_string())
}

/// Join notices into one message-box body, capping the list so a
/// 200-file drop cannot produce an unbounded dialog. The count of
/// omitted items is stated, not swallowed — including every item a
/// counted summary past the cap stood for, so the stated total still
/// accounts for the whole drop.
pub fn notices_text(notices: &[String]) -> String {
    const MAX_SHOWN: usize = 8;
    let mut text = notices
        .iter()
        .take(MAX_SHOWN)
        .map(|notice| notice_line(notice))
        .collect::<Vec<_>>()
        .join("\n");
    if notices.len() > MAX_SHOWN {
        let omitted: usize = notices[MAX_SHOWN..]
            .iter()
            .map(|notice| notice_item_count(notice))
            .fold(0usize, usize::saturating_add);
        text.push_str(&format!(
            "\n\u{2026}and {omitted} more dropped item(s) were not acted on."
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
    fn main_drop_refused_behind_welcome_dialog() {
        // Welcome's own flag refuses the drop even in the window
        // before its counted modal slot lands; the counted-modal
        // check alone once let a drop onto the exposed main window
        // (X11 modal
        // transient is only a WM hint; XDND still delivers) load
        // behind Welcome — its Record/recent choices could then
        // overwrite the dropped file, and the drop's dirty-gate
        // prompt could stack under its sheet. Every other open
        // drain (ShowMe, Finder open-documents, file-watch) already
        // gates on Welcome for exactly this.
        assert_eq!(main_drop_refusal(false, false, false), None);
        assert_eq!(
            main_drop_refusal(false, true, false),
            Some("Close the open dialog before dropping a macro file onto the main window.")
        );
        assert_eq!(
            main_drop_refusal(true, false, false),
            Some("Close the open dialog before dropping a macro file onto the main window.")
        );
        assert_eq!(
            main_drop_refusal(false, false, true),
            Some("Stop playback/recording before dropping a macro file onto the main window.")
        );
        // A dialog refusal wins over transport, matching the
        // handler's historical check order.
        assert_eq!(
            main_drop_refusal(false, true, true),
            Some("Close the open dialog before dropping a macro file onto the main window.")
        );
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
        let plan =
            plan_main_drop_with(&[locked.clone(), real.clone()], &mut probe, &mut |_| Ok(()));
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

    #[test]
    fn unloadable_mcr_does_not_block_a_later_loadable_one() {
        // A readable but unloadable macro (malformed line, past the
        // size cap) used to claim the single open slot just like a
        // missing/unreadable one once did: the dirty-document prompt
        // ran, the load then failed, and the loadable macro behind
        // it was turned away with "only the first dropped macro
        // opens" even though nothing had opened. Name the unloadable
        // file with its load error and let the next macro open; a
        // drop of only unloadable macros opens nothing, so it never
        // prompts about unsaved changes either.
        let dir = temp_dir("main-unloadable");
        let broken = dir.join("broken.mcr");
        let real = dir.join("real.mcr");
        fs::write(&broken, "LABEL\n").unwrap();
        fs::write(&real, "COMMENT : x\n").unwrap();
        let plan = plan_main_drop(&[broken.clone(), real.clone()]);
        assert_eq!(plan.open, Some(real));
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("broken.mcr")
                && plan.notices[0].contains("could not be loaded"),
            "{:?}",
            plan.notices
        );
        let plan = plan_main_drop(&[broken]);
        assert_eq!(plan.open, None);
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
    fn notices_text_counts_a_summary_past_the_cap_at_its_full_weight() {
        // Callers append the counted overflow summary after the
        // per-path notices. Past the shown cap it used to fold into
        // the omitted count as ONE item, so a 300-file drop (256
        // queued + 44 overflow) accounted for only 257 items in the
        // notice whose whole job is accounting for the drop.
        let mut notices: Vec<String> = (0..10).map(|i| format!("n{i}")).collect();
        notices.push(overflow_notice(44).unwrap());
        let text = notices_text(&notices);
        assert!(text.contains("46 more"), "{text}");
        // The open-documents summary reaches the same list through
        // the main window and folds the same way.
        let mut notices: Vec<String> = (0..9).map(|i| format!("n{i}")).collect();
        notices.push("\u{2026}and 7 more document(s) were not opened.".to_string());
        let text = notices_text(&notices);
        assert!(text.contains("8 more"), "{text}");
        // A summary inside the shown cap is shown verbatim, and a
        // per-path notice that merely starts like a summary (it ends
        // with the per-path reason) still weighs one item.
        let summary = overflow_notice(5).unwrap();
        assert_eq!(notices_text(std::slice::from_ref(&summary)), summary);
        let mut notices: Vec<String> = (0..8).map(|i| format!("n{i}")).collect();
        notices.push(format!(
            "{summary} is not a .mcr macro file and was not opened."
        ));
        let text = notices_text(&notices);
        assert!(text.contains("1 more"), "{text}");
        // Absurd summary counts saturate instead of overflowing.
        let mut notices: Vec<String> = (0..8).map(|i| format!("n{i}")).collect();
        notices.push(overflow_notice(usize::MAX).unwrap());
        notices.push(overflow_notice(usize::MAX).unwrap());
        let text = notices_text(&notices);
        assert!(text.contains(&format!("{} more", usize::MAX)), "{text}");
    }

    #[test]
    fn notices_text_escapes_controls_and_bounds_each_line() {
        // A name with a newline/CR/ESC/bidi override must not forge
        // extra notice lines or reorder its own notice.
        let text = notices_text(&["a\nb\rc\u{1b}d\u{202e}e.txt was not opened.".to_string()]);
        assert!(!text.contains('\n'), "{text:?}");
        assert!(text.contains("a\\nb\\rc\\u{1b}d\\u{202e}e.txt"), "{text:?}");
        // One very long path is elided in the middle (marked, tail
        // with the file name kept), not handed to the dialog whole.
        let long = format!("{}tail.mcr was not opened.", "a".repeat(1000));
        let text = notices_text(&[long]);
        assert!(text.chars().count() <= 384, "{}", text.chars().count());
        assert!(text.contains('\u{2026}'), "{text}");
        assert!(text.ends_with("tail.mcr was not opened."), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn dropped_name_with_newline_cannot_forge_a_notice_line() {
        let dir = temp_dir("newline-name");
        let evil = dir.join("evil\nfake.mcr was opened.txt");
        fs::write(&evil, "hi").unwrap();
        let plan = plan_main_drop(&[evil]);
        assert_eq!(plan.open, None);
        let text = notices_text(&plan.notices);
        assert_eq!(text.lines().count(), 1, "{text:?}");
        assert!(text.contains("evil\\nfake"), "{text:?}");
        // The notice is already a bounded escaped line before any
        // rendering, and rendering it is idempotent (no double
        // escaping of the `\n` it now contains).
        assert_eq!(plan.notices.len(), 1);
        assert_eq!(plan.notices[0].lines().count(), 1, "{:?}", plan.notices);
        assert_eq!(text, plan.notices[0]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_notice_line_bounds_and_escapes_a_load_error_path() {
        // Ordinary paths render exactly as `display()`.
        let normal = Path::new("/tmp/macros/hello world.mcr");
        assert_eq!(path_notice_line(normal), normal.display().to_string());
        // A crafted name cannot forge a line in the load-error body
        // (or the matching log line) it is spliced into: newline,
        // CR, tab, ESC and a bidi override all render escaped, so
        // the composed message keeps exactly its own two lines.
        let evil = Path::new("/tmp/evil\nCannot load fake.mcr:\r\t\u{1b}\u{202e}x.mcr");
        let line = path_notice_line(evil);
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(
            line.contains("evil\\nCannot load fake.mcr:\\r\\t\\u{1b}\\u{202e}x.mcr"),
            "{line:?}"
        );
        let body = format!("Cannot load {line}:\nparse failed");
        assert_eq!(body.lines().count(), 2, "{body:?}");
        assert!(body.ends_with("\nparse failed"), "{body:?}");
        // An extreme-length path is elided in the middle, keeping
        // the file-name tail, instead of an unbounded first line.
        let long = PathBuf::from(format!("/tmp/{}tail.mcr", "a".repeat(1000)));
        let line = path_notice_line(&long);
        assert!(line.chars().count() <= 384, "{}", line.chars().count());
        assert!(line.contains('\u{2026}'), "{line}");
        assert!(line.ends_with("tail.mcr"), "{line}");
    }

    #[test]
    fn path_notice_line_escapes_zero_width_and_soft_hyphen() {
        // Zero-width format chars, the word joiner, the soft hyphen
        // and a BOM used to survive verbatim, so a crafted name was
        // indistinguishable from the same name without them in the
        // dialog/log. Each now renders escaped (not dropped, so two
        // such names stay visibly distinct), like the bidi controls.
        let evil =
            Path::new("/tmp/a\u{200b}b\u{200c}c\u{200d}d\u{2060}e\u{00ad}f\u{feff}g\u{202e}h.mcr");
        let line = path_notice_line(evil);
        assert_eq!(
            line,
            "/tmp/a\\u{200b}b\\u{200c}c\\u{200d}d\\u{2060}e\\u{ad}f\\u{feff}g\\u{202e}h.mcr"
        );
        assert!(
            !line.contains([
                '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{00ad}', '\u{feff}', '\u{202e}'
            ]),
            "{line:?}"
        );
        // The plain twin renders differently, and re-rendering an
        // already-escaped notice is idempotent (plan notices are
        // escaped from birth, then `notices_text` re-applies it).
        assert_ne!(line, path_notice_line(Path::new("/tmp/abcdefgh.mcr")));
        assert_eq!(notices_text(std::slice::from_ref(&line)), line);
        // Ordinary Unicode is untouched: precomposed and combining
        // accents, CJK, RTL-script letters without bidi controls,
        // and an emoji with its variation selector.
        for name in [
            "/tmp/caf\u{e9} ti\u{1ebf}ng.mcr",
            "/tmp/cafe\u{301} a\u{302}\u{301}.mcr",
            "/tmp/\u{5b8f}\u{91cf}.mcr",
            "/tmp/\u{645}\u{631}\u{62d}\u{628}\u{627}.mcr",
            "/tmp/\u{2764}\u{fe0f}.mcr",
        ] {
            assert_eq!(path_notice_line(Path::new(name)), name, "{name:?}");
        }
    }

    #[test]
    fn path_notice_line_escapes_the_full_invisible_set() {
        // Beyond zero-width/soft-hyphen: the Arabic letter mark,
        // combining grapheme joiner, line/paragraph separators,
        // bidi isolates, an unassigned invisible-operator slot,
        // interlinear annotation anchors, the language tag, a tag
        // char outside a flag sequence, the Mongolian vowel
        // separator and a Khmer inherent vowel all escape, so a
        // crafted name cannot hide inside or reorder its notice.
        let evil = Path::new(
            "/tmp/a\u{61c}b\u{34f}c\u{2028}d\u{2029}e\u{2066}f\u{2069}g\u{2065}h\
             \u{fff9}i\u{e0001}j\u{e0067}k\u{180e}l\u{17b4}m.mcr",
        );
        let line = path_notice_line(evil);
        assert_eq!(
            line,
            "/tmp/a\\u{61c}b\\u{34f}c\\u{2028}d\\u{2029}e\\u{2066}f\\u{2069}g\\u{2065}h\
             \\u{fff9}i\\u{e0001}j\\u{e0067}k\\u{180e}l\\u{17b4}m.mcr"
        );
        assert_eq!(line.lines().count(), 1, "{line:?}");
        // Re-rendering through `notices_text` stays idempotent.
        assert_eq!(notices_text(std::slice::from_ref(&line)), line);
        // Blank placeholders outside their script escape too: a
        // Hangul filler and the braille blank between Latin
        // letters, a stray variation selector and a Mongolian
        // free variation selector after a Latin letter.
        let stray = Path::new("/tmp/a\u{3164}b\u{2800}c \u{fe0f}d\u{180b}e.mcr");
        assert_eq!(
            path_notice_line(stray),
            "/tmp/a\\u{3164}b\\u{2800}c \\u{fe0f}d\\u{180b}e.mcr"
        );
        // The same chars inside their script spelling render as
        // written: a subdivision-flag tag sequence, a Hangul
        // filler beside Hangul, the braille blank between cells
        // and a Mongolian selector after a Mongolian letter.
        for name in [
            "/tmp/\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}.mcr",
            "/tmp/\u{ac00}\u{3164}\u{ac00}.mcr",
            "/tmp/\u{2801}\u{2800}\u{2801}.mcr",
            "/tmp/\u{1820}\u{180b}.mcr",
        ] {
            assert_eq!(path_notice_line(Path::new(name)), name, "{name:?}");
        }
        // Notice mode escapes even a joining ZWJ (unlike the
        // title/label rendering): names differing only by one
        // stay visibly distinct in the dialog/log.
        let joined = Path::new("/tmp/\u{1f468}\u{200d}\u{1f469}.mcr");
        assert_eq!(
            path_notice_line(joined),
            "/tmp/\u{1f468}\\u{200d}\u{1f469}.mcr"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropped_name_with_zero_width_cannot_impersonate_a_plain_name() {
        // End to end through drop planning: the rejected file's
        // notice names it escaped, before any rendering.
        let dir = temp_dir("zero-width-name");
        let evil = dir.join("safe\u{200b}\u{00ad}.mcr.txt");
        fs::write(&evil, "hi").unwrap();
        let plan = plan_main_drop(&[evil]);
        assert_eq!(plan.open, None);
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("safe\\u{200b}\\u{ad}.mcr.txt"),
            "{:?}",
            plan.notices
        );
        assert!(
            !plan.notices[0].contains(['\u{200b}', '\u{00ad}']),
            "{:?}",
            plan.notices
        );
        assert_eq!(notices_text(&plan.notices), plan.notices[0]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn plan_notices_are_bounded_lines_on_every_branch() {
        // Reject, extra-macro and launcher-duplicate notices all
        // carry the crafted name as one escaped line, and a missing
        // macro under an extreme-length path is elided with its
        // reason kept — before any `notices_text` rendering.
        let dir = temp_dir("bounded-notices");
        let evil = dir.join("evil\nfake.mcr");
        fs::write(&evil, "COMMENT : x\n").unwrap();
        let junk = dir.join("junk\r\u{1b}.txt");
        fs::write(&junk, "hi").unwrap();
        let missing_long = PathBuf::from(format!("/tmp/{}gone.mcr", "b".repeat(1000)));

        let plan = plan_main_drop(&[junk, evil.clone(), evil.clone(), missing_long]);
        assert_eq!(plan.open, Some(evil.clone()));
        assert_eq!(plan.notices.len(), 3, "{:?}", plan.notices);
        for notice in &plan.notices {
            assert_eq!(notice.lines().count(), 1, "{notice:?}");
            assert!(notice.chars().count() <= 384, "{notice:?}");
            assert!(!notice.contains('\u{1b}'), "{notice:?}");
        }
        assert!(
            plan.notices[0].contains("junk\\r\\u{1b}.txt"),
            "{:?}",
            plan.notices
        );
        assert!(
            plan.notices[1].contains("evil\\nfake.mcr"),
            "{:?}",
            plan.notices
        );
        assert!(
            plan.notices[1].contains("only the first"),
            "{:?}",
            plan.notices
        );
        assert!(plan.notices[2].contains('\u{2026}'), "{:?}", plan.notices);
        assert!(
            plan.notices[2].ends_with("gone.mcr could not be found and was not opened."),
            "{:?}",
            plan.notices
        );

        let plan = plan_launcher_drop(std::slice::from_ref(&evil), std::slice::from_ref(&evil));
        assert!(plan.add.is_empty());
        assert_eq!(plan.notices.len(), 1, "{:?}", plan.notices);
        assert_eq!(plan.notices[0].lines().count(), 1, "{:?}", plan.notices);
        assert!(
            plan.notices[0].contains("evil\\nfake.mcr"),
            "{:?}",
            plan.notices
        );
        assert!(
            plan.notices[0].contains("already in the launcher"),
            "{:?}",
            plan.notices
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_duplicate_matches_separator_and_dot_spellings() {
        // The same file under a `//` or `/./` spelling is already in
        // the launcher, not a second entry (the drop queue already
        // de-duplicates those spellings within one gesture).
        let dir = temp_dir("launcher-spelling");
        let a = dir.join("a.mcr");
        fs::write(&a, "COMMENT : x\n").unwrap();
        let existing = vec![a];
        let variants = vec![
            PathBuf::from(format!("{}//a.mcr", dir.display())),
            PathBuf::from(format!("{}/./a.mcr", dir.display())),
        ];
        let plan = plan_launcher_drop(&variants, &existing);
        assert!(plan.add.is_empty(), "{:?}", plan.add);
        assert_eq!(plan.notices.len(), 2, "{:?}", plan.notices);
        assert!(
            plan.notices
                .iter()
                .all(|n| n.contains("already in the launcher")),
            "{:?}",
            plan.notices
        );
        let _ = fs::remove_dir_all(&dir);
        // A leading `./` is spelling noise too, `..` is not (it can
        // cross a symlink), and the Windows case fold is per
        // component so separator style cannot defeat it.
        assert!(same_path_spelling(Path::new("./a.mcr"), Path::new("a.mcr")));
        assert!(!same_path_spelling(
            Path::new("dir/../a.mcr"),
            Path::new("a.mcr")
        ));
        assert!(path_components_match(
            Path::new("Macros/./A.mcr"),
            Path::new("macros/a.MCR"),
            true
        ));
        assert!(!path_components_match(
            Path::new("Macros/A.mcr"),
            Path::new("macros/a.MCR"),
            false
        ));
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
    fn double_delivered_overflow_is_not_counted_twice() {
        // One gesture past the queue bound arriving through BOTH
        // delivery routes (per-path batches and one batch, either
        // order) is still one gesture: the paths the bound turned
        // away must not be counted again when the second route
        // re-delivers them, or the notice claims twice as many
        // unacted items as were dropped.
        let batch: Vec<PathBuf> = (0..MAX_PATHS_PER_DROP + 10)
            .map(|i| PathBuf::from(format!("f{i}.mcr")))
            .collect();
        let queue = new_drop_queue();
        queue_dropped_batch(&queue, batch.clone(), 0);
        // Second route re-delivers the whole gesture.
        queue_dropped_batch(&queue, batch.clone(), 0);
        for path in &batch {
            queue_dropped_path(&queue, path.clone());
        }
        let drained = drain_drops(&queue);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].paths.len(), MAX_PATHS_PER_DROP);
        assert_eq!(drained[0].overflow, 10, "{:?}", drained[0].overflow);
        // The drain forgets the turned-away paths too: the same
        // files dropped in a later gesture count afresh.
        queue_dropped_batch(&queue, batch, 0);
        let drained = drain_drops(&queue);
        assert_eq!(drained[0].overflow, 10);
    }

    #[test]
    fn queued_drop_deduplicates_dot_spelling() {
        // `./a.mcr` and `a.mcr` are one dropped file (the launcher
        // duplicate check already treats them so); queueing both
        // spellings must not draw a spurious "only the first
        // dropped macro opens" notice for the file that opened.
        let queue = new_drop_queue();
        queue_dropped_path(&queue, PathBuf::from("./a.mcr"));
        queue_dropped_path(&queue, PathBuf::from("a.mcr"));
        queue_dropped_batch(&queue, vec![PathBuf::from("a.mcr")], 0);
        assert_eq!(
            drain_drops(&queue),
            vec![DrainedDrop {
                paths: vec![PathBuf::from("./a.mcr")],
                overflow: 0,
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn folder_named_mcr_and_broken_symlink_do_not_block_a_later_real_one() {
        // A folder whose name ends in `.mcr` is a folder, not a
        // macro, and a dangling `.mcr` symlink is not found; neither
        // may claim the single open slot ahead of a real macro.
        let dir = temp_dir("folder-symlink");
        let folder = dir.join("folder.mcr");
        fs::create_dir(&folder).unwrap();
        let broken = dir.join("broken.mcr");
        std::os::unix::fs::symlink(dir.join("gone.mcr"), &broken).unwrap();
        let real = dir.join("real.mcr");
        fs::write(&real, "COMMENT : x\n").unwrap();
        let plan = plan_main_drop(&[folder, broken, real.clone()]);
        assert_eq!(plan.open, Some(real));
        assert_eq!(plan.notices.len(), 2, "{:?}", plan.notices);
        assert!(plan.notices[0].contains("folder"), "{:?}", plan.notices);
        assert!(
            plan.notices[1].contains("could not be found"),
            "{:?}",
            plan.notices
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn percent_and_unicode_names_open_verbatim_not_uri_decoded() {
        // Delivery hands over real paths (the toolkit parses any
        // `file://` URI list itself), so planning must never
        // percent-decode: a file literally named with `%20`, spaces
        // and Unicode opens under exactly that name.
        let dir = temp_dir("verbatim-name");
        let real = dir.join("my macro %20 caf\u{e9} \u{5b8f}.mcr");
        fs::write(&real, "COMMENT : x\n").unwrap();
        let plan = plan_main_drop(std::slice::from_ref(&real));
        assert_eq!(plan.open, Some(real));
        assert!(plan.notices.is_empty(), "{:?}", plan.notices);
        let _ = fs::remove_dir_all(&dir);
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
