//! Real Linux backend (ENG-10): X11 input injection + clipboard +
//! screen geometry + screen capture/pixel reads + EWMH/ICCCM window
//! enumeration/manipulation, delegating everything else to
//! [`HeadlessHost`] (which already has real Linux `/proc` process
//! scans and `xdg-open`/exec launchers).
//!
//! Scope, honestly: this is an X11 backend (via `enigo`'s x11rb
//! transport, `arboard`'s X11 clipboard, and a direct x11rb
//! `GetImage` on the root window for capture). On a Wayland session
//! it reaches XWayland clients only. On a Wayland-native session
//! (no XWayland) input injection goes through the xdg-desktop-portal
//! RemoteDesktop interface instead (`linux_wayland.rs`: consent
//! dialog once, restore token after), global hotkeys go through
//! the GlobalShortcuts portal (`linux_wayland_hotkeys.rs`: consent
//! dialog, compositor-chosen triggers), and recording goes through
//! the InputCapture portal + libei (`linux_wayland_input_capture.rs`:
//! consent dialog, barrier-triggered capture that diverts input
//! from the desktop while active — not X11-equivalent recording),
//! and screen capture reads PipeWire frames from that same
//! RemoteDesktop+ScreenCast session (`linux_wayland_capture.rs`,
//! no second consent), and text clipboard goes through the
//! Clipboard portal on that session too
//! (`linux_wayland_clipboard.rs`: `RequestClipboard` before
//! `Start`, selection served while the session lives; a portal
//! without clipboard support degrades clipboard commands only);
//! window ops still have no native path there. The session is
//! classified up front ([`linux_session`]: X11 / Wayland+XWayland /
//! Wayland-native / headless) and every degraded or partial mode
//! says so once at host creation — GUI/launcher startup, queued
//! for the GUI warning dialog as well as stderr, with the first
//! backend use as a same-`Once` backstop — in particular a
//! Wayland+XWayland session, where X11 calls *succeed* but only see
//! XWayland clients, is no longer silent. With no `DISPLAY`
//! (headless `--play`, cron, CI, Wayland without XWayland) every
//! X11 operation degrades to the previous no-op behaviour, loudly,
//! never a silent pretend-success.
//!
//! Input recording / global hotkeys / `watch_any_input` are real
//! X11 implementations (XInput2 raw events + `XGrabKey`, below), and
//! `block_input` is a real XInput2 per-device grab of the physical
//! slave devices (below) — the XTEST slaves our own injection uses
//! stay ungrabbed, mirroring Win32 `BlockInput` letting `SendInput`
//! through while physical input is blocked.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, ImageFormat,
    ImageOrder, InputFocus, MapState, StackMode,
};
use x11rb::rust_connection::RustConnection;

use super::headless::{
    linux_process_enumeration, linux_process_enumeration_stoppable,
    linux_process_exists_checked_from, linux_process_exists_checked_playback_from_stoppable,
    linux_process_exists_from_stoppable, linux_process_list_enumeration_failure, HeadlessHost,
    LINUX_PROCESS_ENUMERATION_WARNING_KEYS, LINUX_PROCESS_PARTIAL_ENUMERATION_KEY,
};
use super::linux_wayland::{PortalInjector, PortalStream, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use super::linux_wayland_capture::{
    PortalScreenCapture, PortalScreenCaptureState, PortalScreenCaptureStatus,
};
use super::linux_wayland_clipboard::PortalClipboardStatus;
use super::linux_wayland_hotkeys::PortalHotkeyClient;
use super::linux_wayland_input_capture::{PortalCaptureStatus, PortalInputCapture};
use super::screen_iface::capture_rect_within_limits;
use crate::host::{
    bounded_warning_line, monotonic_tick_ms, warning_identity, warning_line, ClipboardTextRead,
    InputWatch, PlatformHost, ScreenCapture, ScreenCaptureRgb24, WarningClaim, WarningGate,
    MAX_WARNING_DIALOGS_PER_KIND,
};
use crate::primitives::{
    canonical_hotkey_vk, HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect,
};

/// Env flag that turns a fresh copy of one of our own binaries into
/// the clipboard-serve helper (see [`register_clipboard_helper`]).
const CLIPBOARD_SERVE_ENV: &str = "OPENRECORDER_CLIPBOARD_SERVE";
/// Set by [`register_clipboard_helper`] in binaries whose `main`
/// checks [`run_clipboard_helper_if_requested`] first. The gate
/// matters: without it, spawning `current_exe` from a test harness
/// or an embedding application would re-run that program instead
/// of serving the clipboard.
static CLIPBOARD_HELPER_REGISTERED: AtomicBool = AtomicBool::new(false);
/// How long clipboard writes stay in-process after a helper spawn
/// failure before the helper is tried again.
const CLIPBOARD_HELPER_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether a clipboard-helper spawn may be attempted: always when
/// no failure is recorded, otherwise once the cooldown since the
/// last failure has elapsed.
fn clipboard_helper_retry_allowed(
    failed_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    match failed_at {
        None => true,
        Some(at) => now.duration_since(at) >= CLIPBOARD_HELPER_RETRY_COOLDOWN,
    }
}

/// Opt this binary into persistent X11 clipboard writes: call once
/// at startup (after [`run_clipboard_helper_if_requested`]).
///
/// On X11 the selection owner must stay alive to serve paste
/// requests, so text set by a short-lived process — a `--play`
/// run, a compiled macro, the GUI after it exits — vanished the
/// moment the process ended, unlike Windows/macOS where the
/// system clipboard persists. With registration, clipboard writes
/// are handed to a detached helper copy of this binary that owns
/// the selection until another application copies something (the
/// `xclip` model); without it, writes stay in-process as before.
pub fn register_clipboard_helper() {
    CLIPBOARD_HELPER_REGISTERED.store(true, Ordering::SeqCst);
}

/// Whether the clipboard-serve env value requests helper mode. The
/// spawn site sets exactly `"1"`; any other value (empty, `0`,
/// garbage leaked from a shell profile or CI environment) must NOT
/// hijack every invocation — including `--help` — into a helper
/// that blocks reading stdin.
fn clipboard_serve_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// Helper-mode entry: if [`CLIPBOARD_SERVE_ENV`] is `1`, read the
/// text to serve from stdin, own the X11 selection with it, print
/// `ready` once ownership is taken (the parent waits for that
/// before reporting the write done, so a following paste/read in
/// the same macro sees the new text), then serve until another
/// owner replaces us and exit. Returns `None` in normal runs.
pub fn run_clipboard_helper_if_requested() -> Option<i32> {
    if !clipboard_serve_requested(std::env::var_os(CLIPBOARD_SERVE_ENV).as_deref()) {
        return None;
    }
    Some(serve_clipboard_helper())
}

/// How long the parent waits for a helper to report `ready`.
/// The helper only takes ownership after the whole text crossed
/// the stdin pipe and was read in full, so a fixed budget makes
/// very large writes time out, get killed, and fall back to
/// in-process ownership (which vanishes when this process exits)
/// even though the helper was making progress. Scale with size
/// at a deliberately slow allowance (pipe transfer plus the
/// helper's read/set copies run far faster than this on an
/// unloaded machine), capped so a stuck helper still cannot
/// stall a macro indefinitely.
fn clipboard_helper_ready_timeout(text_len: usize) -> std::time::Duration {
    const BASE_SECS: u64 = 5;
    const BYTES_PER_EXTRA_SEC: usize = 16 * 1024 * 1024;
    const MAX_SECS: u64 = 60;
    let extra = (text_len / BYTES_PER_EXTRA_SEC) as u64;
    std::time::Duration::from_secs((BASE_SECS + extra).min(MAX_SECS))
}

/// Whether the serving helper should exit: the selection owner
/// recorded right after it took ownership is gone (replaced,
/// cleared, or the display stopped answering — `None`). The
/// helper must never re-assert ownership to find out; see
/// [`serve_clipboard_text`].
fn clipboard_helper_owner_gone(recorded_owner: u32, current_owner: Option<u32>) -> bool {
    current_owner != Some(recorded_owner)
}

fn serve_clipboard_helper() -> i32 {
    use std::io::{Read as _, Write as _};
    let mut text = String::new();
    if std::io::stdin().read_to_string(&mut text).is_err() {
        return 1;
    }
    serve_clipboard_text(text, || {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "ready")
            .and_then(|_| stdout.flush())
            .is_ok()
    })
}

/// Own the X11 selection with `text`, report readiness via
/// `on_ready` once ownership is taken, then serve until another
/// owner replaces us (or the display goes away) and return 0.
///
/// The text is set exactly once. `arboard`'s background server
/// thread answers paste requests for as long as the `Clipboard`
/// stays alive, so blocking for the helper's lifetime only
/// needs watching the selection owner window — the previous
/// shape set the text, printed `ready`, then re-owned it with
/// `set().wait().text(..)`, and that second ownership assertion
/// could land *after* a newer copy (the parent proceeds at
/// `ready`, so a following write's helper, or the user copying
/// elsewhere, could take ownership first) and silently restore
/// this helper's stale text over it. Polling the owner also
/// replaces the old watchdog's full-text read-back every 10s,
/// which materialized the whole clipboard (ours or a later
/// owner's, unbounded) just to notice replacement, and drops
/// two whole-text clones from the ready path.
fn serve_clipboard_text(text: String, on_ready: impl FnOnce() -> bool) -> i32 {
    let Ok(mut clipboard) = arboard::Clipboard::new() else {
        return 1;
    };
    if clipboard.set_text(text).is_err() {
        return 1;
    }
    // A second connection purely to watch ownership; connecting
    // after the set keeps a probe failure from claiming a write
    // that then has no lifetime watcher (no `ready` yet, so the
    // parent falls back in-process).
    let Ok((conn, _screen)) = x11rb::connect(None) else {
        return 1;
    };
    let Some(clipboard_atom) = conn
        .intern_atom(false, b"CLIPBOARD")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
    else {
        return 1;
    };
    let owner = |conn: &RustConnection| -> Option<u32> {
        conn.get_selection_owner(clipboard_atom)
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.owner)
    };
    let Some(recorded_owner) = owner(&conn) else {
        return 1;
    };
    if recorded_owner == u32::from(AtomEnum::NONE) {
        // Cleared again before ownership could even be observed:
        // the write did not stick, so report failure and let the
        // parent's fallback redo it instead of claiming success.
        return 1;
    }
    if !on_ready() {
        return 1;
    }
    // Serve until replaced/cleared or the display dies (logout,
    // Xvfb teardown — an unbounded wait would leak the helper).
    // `clipboard` must stay alive: dropping it hands the data to
    // a clipboard manager and ends serving.
    let _serving = clipboard;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if clipboard_helper_owner_gone(recorded_owner, owner(&conn)) {
            return 0;
        }
    }
}

/// Outcome of one CLOSE/SWITCH/MOVE WINDOW attempt, keeping
/// backend-unavailable, OS-refused, and enumeration-failed
/// distinct from a merely not-found title (a silent no-op on
/// every backend).
#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowOpOutcome {
    Unavailable,
    NotFound,
    Succeeded,
    /// The window was found but the X server refused the op;
    /// the detail may carry an appended partial-enumeration
    /// note when the match came from an incomplete list.
    Failed(String),
    /// Enumeration failed and no window matched, so the caption
    /// was never (fully) searched — not a not-found result.
    EnumerationFailed(String),
    /// The op ran, but degraded: on a match collected before
    /// enumeration failed partway (a later matching window may
    /// have been missed, so the window acted on may not be the
    /// intended one), or through the direct X11 fallback
    /// because whether a window manager is running could not
    /// be determined (a running WM may override or ignore it).
    Degraded(String),
}

/// One CLOSE/SWITCH/MOVE leg's result plus its WM-detection
/// failure, when the leg ran through the direct X11 fallback
/// because `has_wm` could not be determined.
type WindowOpResult = (Result<(), String>, Option<String>);

/// Dedup key for the IF/WAIT FOR WINDOW partial-enumeration
/// warning (see [`linux_window_match_partial_enumeration_warning`]).
const LINUX_WINDOW_PARTIAL_ENUMERATION_KEY: &str = "linux-window-partial-enumeration";

/// Every warn-once key for a failed window enumeration, across
/// surfaces (picker list, lookup partial match, window ops,
/// MOVE-dialog probe, and the no-X11 lookup/ops unavailable
/// warnings): they all enumerate the same desktop windows, so a
/// clean enumeration on any surface ends the failure episode
/// for all of them. Re-arming only the surface's own key left
/// the others latched — a clean picker scan after a playback
/// failure meant the next playback failure stayed silent (and
/// vice versa). The window-operations refusal key
/// (`linux-window-ops`) is not in the family: a clean
/// enumeration proves nothing about a refused operation. The
/// foreground-determination keys are not either: they read the
/// active window/focus, not the window list, so a clean list
/// proves nothing about a still-failing foreground read (and a
/// clean foreground read must not re-arm a list warning).
pub(super) const LINUX_WINDOW_ENUMERATION_WARNING_KEYS: [&str; 6] = [
    "window-list-unavailable",
    LINUX_WINDOW_PARTIAL_ENUMERATION_KEY,
    "linux-window-enumeration-unavailable",
    "linux-window-info-unavailable",
    "window-lookup-unavailable",
    "window-ops-unavailable",
];

/// Warn-once `(key, message)` for a window match collected
/// before X11 enumeration failed partway: the match counts,
/// but a later matching window may have been missed.
fn linux_window_match_partial_enumeration_warning(
    title: &str,
    detail: &str,
) -> (&'static str, String) {
    (
        LINUX_WINDOW_PARTIAL_ENUMERATION_KEY,
        format!(
            "window {title:?} matched a window already found, but \
             enumerating the desktop windows failed partway \
             ({detail}) — a later matching window may have been missed"
        ),
    )
}

/// IF WINDOW EXISTS / WAIT FOR WINDOW enumeration failure with
/// no match: the throw itself is kept (a command error, not
/// false-forever), naming the searched caption.
fn linux_window_lookup_enumeration_failure(title: &str, detail: &str) -> String {
    format!(
        "could not check whether window {title:?} exists: the desktop \
         windows could not be enumerated ({detail}) — this is not a \
         \"window not found\" result"
    )
}

/// Warn-once `(key, message)` for the edit-dialog window-picker
/// list when enumeration fails partway: the combo keeps
/// whatever titles were collected instead of silently looking
/// like the whole desktop. Shares the unavailable list's key;
/// a clean enumeration on any surface re-arms the whole
/// family (see [`LINUX_WINDOW_ENUMERATION_WARNING_KEYS`]).
fn linux_window_list_enumeration_failure(detail: &str) -> (&'static str, String) {
    (
        "window-list-unavailable",
        format!(
            "the window list may be incomplete (enumerating the desktop \
             windows failed partway: {detail}) — window-picker lists \
             may be missing windows, so type the window title by hand"
        ),
    )
}

/// IF WINDOW EXISTS / WAIT FOR WINDOW decision over one
/// enumeration: a match collected before a partway failure
/// still counts (existence is proven) with a warn-once naming
/// the caption; no match plus a failure keeps the lookup throw
/// naming the caption, never a silent not-found. A clean
/// enumeration re-arms the warning on both surfaces (the GUI
/// gate via `rearm`, the headless/Test stderr dedup), even if
/// a stop landed during it; the stop suppresses the warning
/// and the throw for the aborted command.
fn linux_window_exists_from_enumeration(
    matched: bool,
    failure: Option<String>,
    title: &str,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> bool {
    if failure.is_none() {
        super::windows_pure::rearm_partial_enumeration_warning(
            LINUX_WINDOW_PARTIAL_ENUMERATION_KEY,
            rearm,
        );
    }
    match (matched, failure) {
        (true, Some(detail)) => {
            if !is_stopped() {
                let (key, msg) = linux_window_match_partial_enumeration_warning(title, &detail);
                super::windows_pure::warn_partial_enumeration(warn, key, msg);
            }
            true
        }
        (false, Some(detail)) => {
            if is_stopped() {
                false
            } else {
                panic!(
                    "{}",
                    linux_window_lookup_enumeration_failure(title, &detail)
                )
            }
        }
        (matched, None) => matched,
    }
}

/// CLOSE/SWITCH/MOVE WINDOW outcome from one enumeration:
/// `found` is the last match collected (if any), `failure`
/// the partway enumeration error, `result` the op's result
/// (with its WM-detection failure) when it ran on the match.
/// A pre-failure match, or a leg that fell back to direct X11
/// because WM detection failed, still runs and surfaces as
/// [`WindowOpOutcome::Degraded`] (a refusal carries every
/// fact); no match plus an enumeration failure is
/// [`WindowOpOutcome::EnumerationFailed`], never the silent
/// clean not-found.
fn linux_window_op_outcome(
    op: &str,
    title: &str,
    found: bool,
    failure: Option<String>,
    result: Option<WindowOpResult>,
) -> WindowOpOutcome {
    let mut notes: Vec<String> = Vec::new();
    if let Some(detail) = failure.as_deref() {
        notes.push(format!(
            "{op} {title:?} ran on a matching window already found, but \
             enumerating the desktop windows failed partway \
             ({detail}) — a later matching window may have been missed, \
             so the window acted on may not be the intended one"
        ));
    }
    if let Some((_, Some(detail))) = &result {
        notes.push(format!(
            "{op} {title:?} ran through the direct X11 fallback because \
             whether a window manager is running could not be determined \
             ({detail}) — a running window manager may override or \
             ignore it"
        ));
    }
    let note = (!notes.is_empty()).then(|| notes.join("; also, "));
    match (found, result) {
        (false, _) => match failure {
            Some(detail) => WindowOpOutcome::EnumerationFailed(format!(
                "{op} {title:?} could not run: the desktop windows could \
                 not be enumerated ({detail}) — this is not a \"window \
                 not found\" result; the command is a no-op until window \
                 enumeration works again"
            )),
            None => WindowOpOutcome::NotFound,
        },
        (true, Some((Ok(()), _))) => match note {
            Some(msg) => WindowOpOutcome::Degraded(msg),
            None => WindowOpOutcome::Succeeded,
        },
        (true, Some((Err(detail), _))) => match note {
            Some(msg) => WindowOpOutcome::Failed(format!("{detail}; also, {msg}")),
            None => WindowOpOutcome::Failed(detail),
        },
        // Found but the op never ran (a stop landed between
        // enumeration and the op): the caller reports through
        // the stop gate, which stays silent.
        (true, None) => WindowOpOutcome::NotFound,
    }
}

/// MOVE WINDOW's two enumeration passes (state leg, then rect
/// leg) combined: a refusal on either leg wins (carrying the
/// other leg's enumeration note), an enumeration failure on
/// either leg surfaces instead of a silent success/not-found,
/// and a window that was there for the state leg but gone for
/// the rect leg is the disappeared refusal.
fn combine_move_window_outcomes(state: WindowOpOutcome, rect: WindowOpOutcome) -> WindowOpOutcome {
    use WindowOpOutcome::*;
    let note = |outcome: &WindowOpOutcome| match outcome {
        EnumerationFailed(msg) | Degraded(msg) => Some(msg.clone()),
        _ => None,
    };
    match (&state, &rect) {
        (Failed(detail), _) => match note(&rect) {
            Some(msg) => Failed(format!("{detail}; also, {msg}")),
            None => state,
        },
        (_, Failed(detail)) => match note(&state) {
            Some(msg) => Failed(format!("{detail}; also, {msg}")),
            None => rect,
        },
        // The state leg acted (cleanly or on a pre-failure
        // match) but the window vanished before the rect leg:
        // the move never happened.
        (Succeeded, NotFound) => {
            Failed("the window disappeared before it could be moved".to_string())
        }
        (Degraded(msg), NotFound) => Failed(format!(
            "the window disappeared before it could be moved; also, {msg}"
        )),
        (EnumerationFailed(_) | Degraded(_), _) => state,
        (_, EnumerationFailed(_) | Degraded(_)) => rect,
        (Succeeded, _) | (_, Succeeded) => Succeeded,
        _ => NotFound,
    }
}

pub struct LinuxHost {
    /// Process scan / open-url / open-file / tick clock.
    inner: HeadlessHost,
    /// Lazily-connected X11 injector. Outer `None` = not connected
    /// yet (or the last connect failed — failures are NOT cached,
    /// like the clipboard below, so a host first touched before
    /// the X server/XWayland socket was ready recovers on the
    /// next command instead of staying dead for the process's
    /// lifetime; the warning still fires only once, and a missing
    /// local display fails fast); `Some(Some(_))` = connected.
    enigo: Mutex<Option<Option<Enigo>>>,
    /// Lazily-opened clipboard, kept alive for the host's lifetime:
    /// on X11 the selection owner must stay connected or the copied
    /// text vanishes with it. Outer `None` = not opened yet (or the
    /// last open failed — failures are NOT cached, so a clipboard
    /// first touched before the X server/XWayland socket was ready
    /// recovers on the next command instead of staying dead for the
    /// process's lifetime); `Some(Some(_))` = open.
    clipboard: Mutex<Option<Option<arboard::Clipboard>>>,
    /// Pids of live clipboard-serve helpers spawned by this host
    /// (see [`register_clipboard_helper`]). A reaper thread per
    /// helper removes its pid on exit; `clipboard_clear` kills any
    /// still serving so cleared text cannot come back.
    clipboard_helper_pids: Arc<Mutex<Vec<i32>>>,
    /// When a helper spawn last failed (no display, fork limits,
    /// ready timeout): stay in-process for a cooldown instead of
    /// paying a spawn per clipboard write, but retry after it — a
    /// transient failure must not silently demote every later
    /// write to in-process ownership (which vanishes on exit) for
    /// the host's whole lifetime.
    clipboard_helper_failed_at: Mutex<Option<std::time::Instant>>,
    /// X11 clipboard change counter (XFixes selection-owner
    /// stream, manager takeovers suppressed), established
    /// lazily on the first counter poll — hosts that never run
    /// the TYPE TEXT dance never subscribe. The count inside
    /// survives watcher reconnects.
    clipboard_counter: Mutex<super::linux_x11_clipboard::ClipboardChangeCounter>,
    /// Lazily-connected x11rb connection for screen capture, cached
    /// like `enigo` (outer `None` = not connected yet or last
    /// connect failed and will be retried, `Some(Some(_))` =
    /// connected). Kept separate from enigo's connection:
    /// enigo does not expose its transport, and FIND PIXEL/IMAGE
    /// loops must not reconnect per capture.
    x11: Mutex<Option<Option<X11Capture>>>,
    /// Sub-notch wheel remainders (vertical, horizontal) in
    /// WHEEL_DELTA units, so repeated small deltas accumulate into
    /// whole enigo scroll clicks instead of being rounded away.
    wheel_residual: Mutex<(i32, i32)>,
    /// Lazily-spawned XGrabKey hotkey thread, cached like `enigo`
    /// (outer `None` = not spawned yet or last spawn failed and
    /// will be retried on the next registration).
    hotkeys: Mutex<Option<Option<HotkeyClient>>>,
    /// Live `block_input(true)` grab thread, if input is currently
    /// blocked by this host. `None` = not blocked (the common case;
    /// `block_input(false)` is then a no-op success, like the
    /// unconditional `BlockInput(false)` at finish/pause/stop).
    block: Mutex<Option<BlockClient>>,
    /// A `block_input(true)` has succeeded since the last failed
    /// one. A failure after a success (the pause/resume re-grab,
    /// or a later run) is a fresh degradation the user must hear
    /// about even when playback's generic block-input-unavailable
    /// warning was already claimed by an earlier failed run —
    /// see `note_block_input_failure`.
    block_succeeded_since_failure: AtomicBool,
    /// Lazily-established portal RemoteDesktop session for
    /// Wayland-native injection, cached like `enigo` (outer `None` =
    /// not tried / dropped after a revoke, `Some(None)` = tried and
    /// unavailable). Establishing it can show the compositor consent
    /// dialog, so it happens on first injected event, never at
    /// startup or for a mere geometry query.
    portal: Mutex<Option<Option<PortalInjector>>>,
    /// Lazily-spawned GlobalShortcuts portal hotkey manager for
    /// Wayland-native sessions, where `XGrabKey` cannot work.
    /// Spawned on first hotkey registration; the manager itself
    /// connects and binds (consent dialog) asynchronously.
    portal_hotkeys: Mutex<Option<PortalHotkeyClient>>,
    /// PipeWire capture stream on the portal session, keyed by
    /// session path. A slot with `capture: None` is a session whose
    /// capture failed or was revoked: capture commands then return
    /// `None` without re-popping consent, until injection
    /// re-establishes a *new* session (different path), which may
    /// capture again. Outer `None` = not tried yet.
    portal_capture: Mutex<Option<PortalCaptureSlot>>,
    /// One-time backend degradation warnings queued for the GUI
    /// (`take_backend_warnings`): portal consent denial / session
    /// loss used to be stderr-only, so a GUI user saw input,
    /// capture, clipboard and hotkeys silently no-op.
    /// `warning_gate` dedupes per kind+subject and caps dialogs
    /// — surface each distinct failure once, never spam a
    /// FIND PIXEL poll or an injection loop.
    backend_warnings: Mutex<Vec<String>>,
    warning_gate: Mutex<WarningGate>,
    last_injected_ms: AtomicI64,
    /// Keysym the current VK_RMENU press went out as (X11 path), so
    /// the matching release targets the same physical key even if
    /// the layout changes mid-chord — resolving AltGr vs Alt_R
    /// independently on down and up could leave one of them stuck.
    rmenu_down_keysym: Mutex<Option<u32>>,
    /// Live keep-awake inhibitors (see [`KeepAwakeState`]).
    keep_awake: Mutex<KeepAwakeState>,
}

/// Refcounted keep-awake inhibitors for playback. Two independent
/// channels, each best-effort:
/// - `org.freedesktop.ScreenSaver.Inhibit` on the session bus —
///   stops the screensaver/blank/lock (GNOME/KDE honour it);
/// - logind `Inhibit("idle:sleep", …, "block")` on the system bus —
///   the returned fd IS the inhibitor; holding it stops idle action
///   and suspend. It deliberately does not name `shutdown`, so the
///   SHUTDOWN command is never blocked by our own inhibitor.
/// Either channel alone still helps; both failing (headless, no
/// D-Bus) degrades to the old behaviour with one warning.
#[derive(Default)]
struct KeepAwakeState {
    count: u32,
    session: Option<(zbus::blocking::Connection, u32)>,
    logind_fd: Option<zbus::zvariant::OwnedFd>,
}

impl KeepAwakeState {
    /// Acquire on the 0→1 transition. Returns `true` when at least
    /// one inhibitor is actually held.
    fn acquire(&mut self) -> bool {
        self.count += 1;
        if self.count > 1 {
            return self.session.is_some() || self.logind_fd.is_some();
        }
        if let Ok(conn) = zbus::blocking::Connection::session() {
            let reply = conn.call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Inhibit",
                &("OpenMacroRecorder", "Macro playback in progress"),
            );
            if let Ok(msg) = reply {
                if let Ok(cookie) = msg.body().deserialize::<u32>() {
                    self.session = Some((conn, cookie));
                }
            }
        }
        if let Ok(conn) = zbus::blocking::Connection::system() {
            let reply = conn.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &(
                    "idle:sleep",
                    "OpenMacroRecorder",
                    "Macro playback in progress",
                    "block",
                ),
            );
            if let Ok(msg) = reply {
                if let Ok(fd) = msg.body().deserialize::<zbus::zvariant::OwnedFd>() {
                    self.logind_fd = Some(fd);
                }
            }
        }
        self.session.is_some() || self.logind_fd.is_some()
    }

    /// Release on the 1→0 transition; extra releases are no-ops.
    fn release(&mut self) {
        if self.count == 0 {
            return;
        }
        self.count -= 1;
        if self.count > 0 {
            return;
        }
        if let Some((conn, cookie)) = self.session.take() {
            let _ = conn.call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "UnInhibit",
                &(cookie,),
            );
        }
        // Dropping the fd releases the logind inhibitor.
        self.logind_fd = None;
    }
}

impl LinuxHost {
    /// Identity of the re-block warning queued by
    /// `note_block_input_failure`; shared with
    /// `note_block_input_success`, which re-arms it.
    const BLOCK_INPUT_REBLOCK_KEY: &'static str = "block-input-reblock-failed";
    const BLOCK_INPUT_REBLOCK_WARNING: &'static str =
        "Linux block_input could not re-block physical input \
         after blocking had succeeded earlier — physical input \
         is no longer blocked while the macro plays";

    pub fn new() -> Self {
        Self::new_with_session(
            linux_session(),
            &SESSION_WARN_ONCE,
            &PENDING_BACKEND_WARNINGS,
        )
    }

    /// Host creation raises the session diagnostic (see
    /// [`raise_session_diagnostic`]): the GUI and the launcher
    /// create their host at startup, so a Wayland-native /
    /// XWayland user is warned on opening the app instead of at
    /// the first record/play/hotkey that happens to touch a
    /// warning path — the portal hotkey/screen paths never do,
    /// XWayland only via a bound hotkey chord, and an empty
    /// launcher store registers nothing at all. The warning is
    /// stashed, not shown: the GUI tick drains it into the
    /// warn-once dialog queue once the main window is up (and
    /// defers while a blocking startup dialog is open), while
    /// headless/`--play` runs keep the stderr line only. A real
    /// X11 session has no diagnostic and stays silent. The
    /// session/`Once`/pending slot are parameters so tests can
    /// inject a fake session kind, like the `*_into` seams
    /// below; production passes the process-wide ones, so a
    /// later backend op re-raising through `warn_session_once`
    /// queues no duplicate.
    fn new_with_session(
        session: LinuxSession,
        once: &std::sync::Once,
        pending: &Mutex<PendingWarningStash>,
    ) -> Self {
        raise_session_diagnostic(session, once, pending);
        Self {
            inner: HeadlessHost::new_without_backend_warning(),
            enigo: Mutex::new(None),
            clipboard: Mutex::new(None),
            clipboard_helper_pids: Arc::new(Mutex::new(Vec::new())),
            clipboard_helper_failed_at: Mutex::new(None),
            clipboard_counter: Mutex::new(super::linux_x11_clipboard::ClipboardChangeCounter::new()),
            x11: Mutex::new(None),
            wheel_residual: Mutex::new((0, 0)),
            hotkeys: Mutex::new(None),
            block: Mutex::new(None),
            block_succeeded_since_failure: AtomicBool::new(false),
            portal: Mutex::new(None),
            portal_hotkeys: Mutex::new(None),
            portal_capture: Mutex::new(None),
            backend_warnings: Mutex::new(Vec::new()),
            warning_gate: Mutex::new(WarningGate::default()),
            last_injected_ms: AtomicI64::new(0),
            rmenu_down_keysym: Mutex::new(None),
            keep_awake: Mutex::new(KeepAwakeState::default()),
        }
    }

    /// Log `msg` to stderr AND queue it for the GUI, once per
    /// kind+subject for this host's lifetime (dialog-capped;
    /// capped warnings still log, with one summary queued).
    fn warn_backend(&self, key: &str, msg: String) {
        // Render bounded/escaped for both surfaces (the message
        // may embed an untrusted path/title/OS error); dedup
        // still keys on the raw key+message.
        match self.claim_warning(key, &msg) {
            WarningClaim::Show { occurrence } => {
                let line = warning_line(&msg, occurrence);
                crate::err_line!("openrecorder: warning: {line}");
                self.push_backend_warning(line);
            }
            WarningClaim::Duplicate => {}
            WarningClaim::Capped {
                summary,
                occurrence,
            } => {
                crate::err_line!("openrecorder: warning: {}", warning_line(&msg, occurrence));
                if let Some(summary) = summary {
                    crate::err_line!("openrecorder: warning: {summary}");
                    self.push_backend_warning(summary.to_string());
                }
            }
        }
    }

    /// Re-arm warning kinds whose degradation just recovered:
    /// the next failure warns again instead of staying latched
    /// for the host's lifetime. Consecutive failures still warn
    /// once (no success intervenes) and dialog caps are not
    /// refunded — the clipboard re-arm pattern, for the
    /// non-clipboard families.
    fn forget_warning_keys(&self, keys: &[&str]) {
        let mut gate = self.warning_gate.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            // Judge the bounded form the pending stash
            // retains, so a re-arm naming an overlong raw key
            // clears a claim the drain made under its fold
            // (and vice versa); short keys pass through.
            gate.forget_key(&bounded_pending_warning_key(key));
        }
    }

    /// Queue the partial-grant warning a portal injection path
    /// captured inside `with_portal` (warned after the call, so
    /// the portal lock is not held while logging/queueing).
    fn warn_portal_partial_grant(&self, warning: Option<(&'static str, &'static str)>) {
        if let Some((key, msg)) = warning {
            self.warn_backend(key, msg.to_string());
        }
    }

    /// A clean window enumeration ends the failure episode on
    /// every surface (picker, lookup, ops, MOVE-dialog probe):
    /// re-arm the whole family, not just this surface's key,
    /// or a later failure on another surface stays silent.
    /// Also re-arms the headless/Test stderr dedup for the
    /// partial-enumeration warning.
    fn rearm_window_enumeration_warnings(&self) {
        super::windows_pure::rearm_partial_enumeration_warning(
            LINUX_WINDOW_PARTIAL_ENUMERATION_KEY,
            Some(&|_| self.forget_warning_keys(&LINUX_WINDOW_ENUMERATION_WARNING_KEYS)),
        );
    }

    /// [`Self::rearm_window_enumeration_warnings`] for the
    /// process enumeration (picker list + playback partial).
    fn rearm_process_enumeration_warnings(&self) {
        super::windows_pure::rearm_partial_enumeration_warning(
            LINUX_PROCESS_PARTIAL_ENUMERATION_KEY,
            Some(&|_| self.forget_warning_keys(&LINUX_PROCESS_ENUMERATION_WARNING_KEYS)),
        );
    }

    fn claim_warning(&self, key: &str, msg: &str) -> WarningClaim {
        self.claim_warning_from(&PENDING_BACKEND_WARNINGS, key, msg)
    }

    /// Claim a warning that reached the host directly,
    /// applying any pending re-arm for its key first. A
    /// recovery reported where no host was reachable leaves
    /// its re-arm in the pending stash, and it used to apply
    /// only at the next drain: a recurrence reaching the
    /// host directly before that drain claimed against the
    /// pre-recovery gate identity, deduped, and was lost
    /// (the drain then applied the re-arm with nothing left
    /// to warn about). Consuming the re-arm here — under
    /// the stash lock, then the gate lock, the drain's own
    /// order, so warn/forget/drain still linearize — makes
    /// the direct recurrence claim afresh. A pending copy
    /// of the same recurrence (stashed after the recovery,
    /// since the re-arm drops older copies) is dropped with
    /// it, or the drain would dialog the same recurrence a
    /// second time; pending copies naming other subjects
    /// stay, as distinct warnings. Re-arms for other keys
    /// are untouched.
    fn claim_warning_from(
        &self,
        slot: &Mutex<PendingWarningStash>,
        key: &str,
        msg: &str,
    ) -> WarningClaim {
        let bounded_key = bounded_pending_warning_key(key);
        let bounded_msg = bounded_pending_warning_message(msg);
        let mut stash = slot.lock().unwrap_or_else(|e| e.into_inner());
        let mut gate = self.warning_gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = stash.forgets.iter().position(|k| k == bounded_key.as_ref()) {
            stash.forgets.remove(pos);
            stash
                .pending
                .retain(|(k, m)| !(k == bounded_key.as_ref() && m == bounded_msg.as_ref()));
            gate.forget_key(&bounded_key);
        }
        gate.claim(&bounded_key, &bounded_msg)
    }

    /// Claim against the gate alone, without consulting the
    /// pending stash: for copies already taken out of it
    /// (the drain, which applies the re-arms itself while
    /// holding the stash lock — consulting the stash again
    /// there would deadlock on the global slot).
    fn claim_warning_gate(&self, key: &str, msg: &str) -> WarningClaim {
        // Claim under the bounded forms the pending stash
        // retains: the same overlong key or message arriving
        // directly and via a pending drain must be one gate
        // identity, not two dialogs. The folds are idempotent
        // (a drained key/message is already bounded), and
        // short keys/messages pass through verbatim. Only the
        // claimed identity is bounded; callers still render
        // the original message.
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .claim(
                &bounded_pending_warning_key(key),
                &bounded_pending_warning_message(msg),
            )
    }

    fn push_backend_warning(&self, msg: String) {
        self.backend_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(msg);
    }

    /// Fold process-wide pending warnings (raised with no host
    /// reachable; already logged to stderr at raise time) into
    /// the GUI queue, once per kind+subject for this host's
    /// lifetime. A capped pending warning queues only the
    /// summary — its own line already reached stderr at raise
    /// time.
    fn queue_pending_backend_warnings(&self, pending: Vec<(String, String)>) {
        for (key, msg) in pending {
            match self.claim_warning_gate(&key, &msg) {
                WarningClaim::Show { occurrence } => {
                    self.push_backend_warning(warning_line(&msg, occurrence))
                }
                WarningClaim::Duplicate => {}
                WarningClaim::Capped { summary, .. } => {
                    if let Some(summary) = summary {
                        crate::err_line!("openrecorder: warning: {summary}");
                        self.push_backend_warning(summary.to_string());
                    }
                }
            }
        }
    }

    /// Drain the pending stash into the GUI queue: apply its
    /// re-arms, then claim its warnings, all while holding the
    /// stash lock. Warn/forget/drain therefore linearize on
    /// that one lock — a recovery (and recurrence) landing
    /// while a drain runs is ordered wholly before it (the
    /// re-arm clears the pre-recovery claim and the recurrence
    /// claims afresh in this drain) or wholly after it (the
    /// re-arm and recurrence wait for the next drain, in that
    /// order). Taking the re-arms and the warnings under
    /// separate locks let a recovery+recurrence slip between
    /// the two takes: the recurrence then claimed against the
    /// pre-recovery gate identity, deduped, and was lost, and
    /// a recovery landing after the warnings were taken still
    /// let the stale warning dialog.
    fn drain_pending_backend_warnings(&self, slot: &Mutex<PendingWarningStash>) {
        let mut summaries = Vec::new();
        {
            let mut stash = slot.lock().unwrap_or_else(|e| e.into_inner());
            let forgets = std::mem::take(&mut stash.forgets);
            let pending = std::mem::take(&mut stash.pending);
            // Re-arms first: a warning stashed after its kind
            // recovered must claim afresh, not dedup against
            // the pre-recovery claim.
            for key in &forgets {
                self.forget_warning_keys(&[key]);
            }
            for (key, msg) in pending {
                match self.claim_warning_gate(&key, &msg) {
                    WarningClaim::Show { occurrence } => {
                        self.push_backend_warning(warning_line(&msg, occurrence))
                    }
                    WarningClaim::Duplicate => {}
                    WarningClaim::Capped { summary, .. } => {
                        if let Some(summary) = summary {
                            summaries.push(summary);
                            self.push_backend_warning(summary.to_string());
                        }
                    }
                }
            }
        }
        for summary in summaries {
            crate::err_line!("openrecorder: warning: {summary}");
        }
    }

    /// Like [`Self::warn_backend`], but every failure still logs
    /// to stderr — only the GUI queue is deduplicated/capped.
    /// For command failures (OPEN FILE, SHUTDOWN, LOCK) where
    /// each occurrence matters in a log even though a dialog per
    /// occurrence would spam: the same subject repeating logs
    /// every time but dialogs once, a different subject gets
    /// its own dialog within the caps.
    fn log_and_queue_first_warning(&self, key: &str, msg: String) {
        match self.claim_warning(key, &msg) {
            WarningClaim::Show { occurrence } => {
                let line = warning_line(&msg, occurrence);
                crate::err_line!("openrecorder: warning: {line}");
                self.push_backend_warning(line);
            }
            WarningClaim::Duplicate => {
                crate::err_line!("openrecorder: warning: {}", bounded_warning_line(&msg));
            }
            WarningClaim::Capped {
                summary,
                occurrence,
            } => {
                crate::err_line!("openrecorder: warning: {}", warning_line(&msg, occurrence));
                if let Some(summary) = summary {
                    crate::err_line!("openrecorder: warning: {summary}");
                    self.push_backend_warning(summary.to_string());
                }
            }
        }
    }

    /// A `block_input(true)` just succeeded. Arm the
    /// success-to-failure transition warning and re-arm the
    /// re-block identity in the gate: blocking demonstrably
    /// works again, so a later failure is a fresh degradation
    /// the user must hear about, not a repeat of the state an
    /// earlier warning described. Repeated failures without an
    /// intervening success still warn once (the flag is cleared
    /// by the first failure), and the gate caps still bound
    /// dialogs if the grab flaps.
    fn note_block_input_success(&self) {
        self.block_succeeded_since_failure
            .store(true, Ordering::SeqCst);
        // Blocking works again: the initial-grab and grab-lost
        // latches re-arm too (the re-grab/hotplug kinds re-arm
        // at their own success sites in the grab thread).
        forget_block_warning("block-input-grab-lost");
        forget_block_warning("block-input-no-devices");
        forget_block_warning("block-input-grab-failed");
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(
                Self::BLOCK_INPUT_REBLOCK_KEY,
                Self::BLOCK_INPUT_REBLOCK_WARNING,
            );
    }

    /// A `block_input(true)` just failed. When blocking has
    /// never succeeded (or has not succeeded since the last
    /// failure) this stays silent: playback queues the generic
    /// `block-input-unavailable` GUI warning for the refusal.
    /// But a failure after a success — pause released the grabs
    /// and the resume re-grab was refused, say because another
    /// client grabbed a device during the pause — used to be
    /// GUI-silent whenever an earlier failed run had already
    /// claimed that generic warning for the host's lifetime, so
    /// the user kept believing input was blocked. Claim the
    /// generic identity here: if it is still unclaimed, queue
    /// it ourselves (playback's identical queue right after is
    /// then the duplicate, so exactly one dialog shows); if it
    /// was already shown, queue the re-block warning under its
    /// own key instead. Either way stderr keeps a line for
    /// headless runs, and clearing the success flag bounds this
    /// to one warning per success-to-failure transition.
    /// `note_block_input_success` re-arms the re-block identity,
    /// so a SECOND transition after a fresh success warns
    /// again instead of staying silent for the host's lifetime
    /// (the generic identity stays spent: playback's own queue
    /// for a plain initial failure must not re-dialog after
    /// every successful run). The gate's dialog caps still
    /// bound a flapping grab: past them each transition is
    /// log-only.
    fn note_block_input_failure(&self) {
        if !self
            .block_succeeded_since_failure
            .swap(false, Ordering::SeqCst)
        {
            return;
        }
        // Must match playback's generic warning verbatim: the
        // host gate dedupes by key+message, which is what makes
        // the two queues collapse into one dialog.
        const GENERIC: &str = "Block keyboard/mouse input during playback is unavailable \
             on this host — physical input will not be blocked while \
             the macro plays";
        match self.claim_warning("block-input-unavailable", GENERIC) {
            WarningClaim::Show { .. } => {
                crate::err_line!("openrecorder: warning: {GENERIC}");
                self.push_backend_warning(GENERIC.to_string());
            }
            WarningClaim::Duplicate => {
                self.warn_backend(
                    Self::BLOCK_INPUT_REBLOCK_KEY,
                    Self::BLOCK_INPUT_REBLOCK_WARNING.to_string(),
                );
            }
            WarningClaim::Capped { summary, .. } => {
                crate::err_line!("openrecorder: warning: {GENERIC}");
                if let Some(summary) = summary {
                    crate::err_line!("openrecorder: warning: {summary}");
                    self.push_backend_warning(summary.to_string());
                }
                self.warn_backend(
                    Self::BLOCK_INPUT_REBLOCK_KEY,
                    Self::BLOCK_INPUT_REBLOCK_WARNING.to_string(),
                );
            }
        }
    }

    /// Surface a clipboard set/clear failure on an established
    /// clipboard. Creation failure already warned in
    /// `with_clipboard` (the `None` case here), and a successful
    /// write queues nothing; a failed write used to be swallowed,
    /// leaving the previous content in place for the next paste.
    fn report_clipboard_write<E: std::fmt::Display>(
        &self,
        key: &str,
        op: &str,
        result: Option<Result<(), E>>,
    ) {
        if matches!(result, Some(Ok(()))) {
            // The write landed: a later failure of the same
            // operation warns again instead of staying latched
            // (the failure message embeds the OS error, so
            // re-arm by key).
            self.forget_warning_keys(&[key]);
        }
        if let Some(Err(e)) = result {
            self.warn_backend(
                key,
                format!(
                    "Linux clipboard {op} failed ({e}) — the previous \
                     clipboard content may still be in place"
                ),
            );
        }
    }

    /// SHUTDOWN/RESTART/LOG OFF through `run` (the real
    /// `run_system_command` in production; a fake in tests, so
    /// the failure path is testable without touching the
    /// session). A refused shutdown (polkit, inhibitor, no
    /// systemd, missing tool) queues a GUI warning like the
    /// Windows/macOS arms instead of panicking into the playback
    /// error surface; playback continues either way, so the
    /// warning is the trace that the machine is NOT going down.
    fn shutdown_system_with(
        &self,
        code: i32,
        is_stopped: &dyn Fn() -> bool,
        run: impl Fn(&[&str], std::time::Duration, &dyn Fn() -> bool) -> SystemCommandOutcome,
    ) {
        if let Some(argv) = shutdown_argv(code) {
            match run(argv, std::time::Duration::from_secs(30), is_stopped) {
                SystemCommandOutcome::Done(Ok(())) => {
                    self.forget_warning_keys(&["shutdown-failed"]);
                }
                // Stop landing during the helper wait, with the
                // helper then exiting nonzero, returns the failure
                // verdict rather than `Stopped`: stay silent for
                // the abort the user asked for, like the macOS
                // arm and the VPN arm below.
                SystemCommandOutcome::Done(Err(e)) if !is_stopped() => {
                    self.log_and_queue_first_warning(
                        "shutdown-failed",
                        shutdown_failure_warning(code, &e),
                    );
                }
                SystemCommandOutcome::Done(Err(_)) => {}
                SystemCommandOutcome::Stopped => {}
            }
        }
    }

    /// LOCK through `run`; see [`Self::shutdown_system_with`].
    /// A silently unlocked workstation is a security surprise,
    /// so the warning says so plainly.
    fn lock_workstation_with(
        &self,
        is_stopped: &dyn Fn() -> bool,
        run: impl Fn(&[&str], std::time::Duration, &dyn Fn() -> bool) -> SystemCommandOutcome,
    ) {
        match run(
            &["loginctl", "lock-session"],
            std::time::Duration::from_secs(10),
            is_stopped,
        ) {
            SystemCommandOutcome::Done(Ok(())) => {
                self.forget_warning_keys(&["lock-failed"]);
            }
            // Same post-wait stop silence as shutdown above.
            SystemCommandOutcome::Done(Err(e)) if !is_stopped() => {
                self.log_and_queue_first_warning("lock-failed", lock_failure_warning(&e));
            }
            SystemCommandOutcome::Done(Err(_)) => {}
            SystemCommandOutcome::Stopped => {}
        }
    }

    /// CLOSE/SWITCH/MOVE WINDOW have no Wayland-native route (no
    /// portal for other clients' windows): without X11 they used
    /// to no-op silently, so playback looked successful while the
    /// window never moved. Warn once, like `window_exists` does
    /// for the lookup leg.
    fn warn_window_ops_unavailable(&self) {
        self.warn_backend(
            "window-ops-unavailable",
            "window operations (CLOSE/SWITCH/MOVE WINDOW) are unavailable \
             in this session (Wayland-native/headless) — those commands \
             are no-ops; enable XWayland or use an X11 session"
                .to_string(),
        );
    }

    /// No usable X11 window enumeration (Wayland-native/headless,
    /// or atom interning failed): distinguish from "no windows
    /// open" — IF WINDOW EXISTS / IN FOCUS are always false here
    /// and WAIT FOR WINDOW (appear) with timeout 0 hangs until
    /// stop while the strip just says "Playing...". Queue a GUI
    /// warning once per kind; WAIT polls this every 500 ms,
    /// dedup keeps it to one. A stop already set stays silent.
    fn warn_window_lookup_unavailable(&self, is_stopped: &dyn Fn() -> bool) {
        if !is_stopped() {
            self.warn_backend(
                "window-lookup-unavailable",
                "window title lookup is unavailable in this session \
                 (Wayland-native/headless) — IF WINDOW EXISTS and \
                 IF WINDOW IN FOCUS always report false and WAIT FOR \
                 WINDOW (appear) can only end via its timeout or \
                 playback stop; enable XWayland or use an X11 session"
                    .to_string(),
            );
        }
    }

    /// Surface a CLOSE/SWITCH/MOVE WINDOW outcome: unavailable,
    /// refused, and enumeration-failed ops warn once (naming
    /// the caption, like the Windows/macOS backends), a merely
    /// not-found title stays a silent no-op, and a clean
    /// outcome — success or genuine not-found after a clean
    /// enumeration — re-arms the warnings. A failure racing a
    /// stop stays silent and keeps its dedup slot.
    fn report_window_op(
        &self,
        op: &str,
        title: &str,
        outcome: Option<WindowOpOutcome>,
        is_stopped: &dyn Fn() -> bool,
    ) {
        match outcome {
            None | Some(WindowOpOutcome::Unavailable) => {
                if !is_stopped() {
                    self.warn_window_ops_unavailable();
                }
            }
            Some(WindowOpOutcome::Failed(detail)) => {
                if !is_stopped() {
                    self.warn_backend(
                        "linux-window-ops",
                        super::windows_pure::window_op_failure_warning(op, title, &detail),
                    );
                }
            }
            Some(WindowOpOutcome::EnumerationFailed(msg) | WindowOpOutcome::Degraded(msg)) => {
                if !is_stopped() {
                    self.warn_backend("linux-window-enumeration-unavailable", msg);
                }
            }
            Some(WindowOpOutcome::Succeeded | WindowOpOutcome::NotFound) => {
                // The clean enumeration re-arms the whole
                // enumeration family; the clean outcome also
                // re-arms the refusal key (existing behaviour).
                self.rearm_window_enumeration_warnings();
                self.forget_warning_keys(&["linux-window-ops"]);
            }
        }
    }

    /// Surface one foreground determination's failure on one
    /// consumer surface: warn once naming the consequence, and
    /// a clean determination re-arms that surface's warning.
    /// Each consumer (title/rect/special) keeps its own key, so
    /// a clean read on one surface cannot re-arm another
    /// surface's still-failing warning into a per-call repeat.
    fn report_foreground_failure(&self, key: &str, consequence: &str, failure: Option<String>) {
        match failure {
            Some(detail) => self.warn_backend(
                key,
                format!(
                    "the foreground window could not be fully \
                     determined ({detail}) — {consequence} until \
                     window enumeration works again"
                ),
            ),
            None => self.forget_warning_keys(&[key]),
        }
    }

    /// Foreground rect with its failure signal, in the strict
    /// tri-state shape: outer `None` = no X11 at all (the
    /// session warning already covers it); `Some((None, _))` =
    /// cleanly no foreground window; `Some((Some(None), _))` =
    /// a foreground window exists (or could not be ruled out)
    /// but its rect could not be read, so a relative move must
    /// not happen; `Some((Some(Some(rect)), _))` = the rect,
    /// possibly of a fallback window or missing its frame when
    /// the failure is present.
    fn foreground_rect_checked(&self) -> Option<(Option<Option<Rect>>, Option<String>)> {
        self.with_x11(|x| {
            if !x.window_ops_available() {
                return (
                    Some(None),
                    Some("window enumeration is unavailable in this session".to_string()),
                );
            }
            let (window, failure) = x.foreground_window_checked();
            let Some(window) = window else {
                // No foreground window found: clean only when
                // the determination itself was clean; a failed
                // determination cannot rule one out.
                return (failure.is_some().then_some(None), failure);
            };
            match x.rect_of_checked(window) {
                Ok(Some((rect, rect_failure))) => (Some(Some(rect)), failure.or(rect_failure)),
                // Died between determination and rect read: the
                // window existed, its rect is simply gone.
                Ok(None) => (Some(None), failure),
                Err(detail) => (Some(None), failure.or(Some(detail))),
            }
        })
    }

    fn stamp_injected(&self) {
        self.last_injected_ms
            .store(self.inner.tick_count(), Ordering::SeqCst);
    }

    /// Run `f` against the X11 injector, connecting on first use.
    /// `None` when there is no usable X11 display.
    fn with_enigo<T>(&self, f: impl FnOnce(&mut Enigo) -> T) -> Option<T> {
        let mut slot = self.enigo.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            // Failure is not cached (see the field doc): retry on
            // the next command so a transiently absent X server
            // does not kill injection for the process's lifetime.
            // The warning is queued for the GUI under its own key:
            // it used to share one stderr-only `Once` with the
            // clipboard and X11-capture failures, so whichever
            // failed first suppressed the other two for the whole
            // process and a GUI user saw none of them.
            match connect_enigo() {
                Ok(enigo) => {
                    *slot = Some(Some(enigo));
                    self.forget_warning_keys(&["x11-input-unavailable"]);
                }
                Err(warning) => {
                    if let Some(msg) = warning {
                        self.warn_backend("x11-input-unavailable", msg);
                    }
                    return None;
                }
            }
        }
        slot.as_mut().and_then(|o| o.as_mut()).map(f)
    }

    fn with_clipboard<T>(&self, f: impl FnOnce(&mut arboard::Clipboard) -> T) -> Option<T> {
        let mut slot = self.clipboard.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            warn_session_once();
            match arboard::Clipboard::new() {
                Ok(c) => {
                    *slot = Some(Some(c));
                    // Creation recovered after an earlier
                    // failure warned: a later loss of the
                    // clipboard warns again.
                    self.warning_gate
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .forget_key("clipboard-unavailable");
                }
                Err(e) => {
                    // Not cached: a transient failure (X server or
                    // XWayland socket not ready at first use) must
                    // not kill the clipboard for the process's
                    // lifetime — the next command retries. The
                    // warning still fires only once per host (and
                    // reaches the GUI queue, not stderr alone).
                    self.warn_backend(
                        "clipboard-unavailable",
                        format!(
                            "Linux clipboard unavailable ({e}) — \
                             clipboard commands will be no-ops"
                        ),
                    );
                    return None;
                }
            }
        }
        slot.as_mut().and_then(|o| o.as_mut()).map(f)
    }

    /// Hand `text` to a detached clipboard-serve helper so it
    /// survives this process exiting (X11 selection ownership).
    /// `false` when no helper is registered, a previous spawn
    /// failed within the retry cooldown, or this spawn did not
    /// report `ready` in time — the caller then falls back to the
    /// in-process write, which is exactly the old behaviour, never
    /// worse.
    fn spawn_clipboard_helper(&self, text: &str) -> bool {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::process::CommandExt as _;
        if !CLIPBOARD_HELPER_REGISTERED.load(Ordering::SeqCst)
            || !clipboard_helper_retry_allowed(
                *self
                    .clipboard_helper_failed_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                std::time::Instant::now(),
            )
        {
            return false;
        }
        let spawned = (|| -> Option<std::process::Child> {
            let exe = std::env::current_exe().ok()?;
            let mut cmd = std::process::Command::new(exe);
            cmd.env(CLIPBOARD_SERVE_ENV, "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            // Own session: a terminal Ctrl-C / SIGHUP aimed at the
            // macro process must not take the clipboard with it.
            // SAFETY: setsid in the forked child before exec.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            cmd.spawn().ok()
        })();
        let Some(mut child) = spawned else {
            *self
                .clipboard_helper_failed_at
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
            return false;
        };
        let pid = child.id() as i32;
        // Feed the text off-thread: it can exceed the pipe buffer,
        // and the helper only sets the selection after stdin EOF.
        if let Some(mut stdin) = child.stdin.take() {
            let bytes = text.as_bytes().to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }
        // Wait (bounded) for the helper to own the selection, so
        // the write is ordered before the macro's next command.
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        if let Some(stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut line = String::new();
                let ready = std::io::BufReader::new(stdout).read_line(&mut line).is_ok()
                    && line.trim() == "ready";
                let _ = tx.send(ready);
            });
        }
        let ready = rx
            .recv_timeout(clipboard_helper_ready_timeout(text.len()))
            .unwrap_or(false);
        if !ready {
            // Kill and reap before returning `false`: the caller
            // falls back to an in-process write immediately, and a
            // helper left alive could still finish reading stdin
            // and take ownership afterwards, overwriting whatever
            // the fallback (or a later copy) put there. SIGKILL
            // cannot be caught, so once `wait` returns the helper
            // can never assert ownership late.
            let _ = child.kill();
            let _ = child.wait();
            *self
                .clipboard_helper_failed_at
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
            return false;
        }
        *self
            .clipboard_helper_failed_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.clipboard_helper_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pid);
        // Reap on exit (ownership replaced) so helpers never pile
        // up as zombies in a long-lived GUI process.
        let pids = Arc::clone(&self.clipboard_helper_pids);
        std::thread::spawn(move || {
            let _ = child.wait();
            pids.lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|&p| p != pid);
        });
        true
    }

    /// Kill any helpers still serving, so a clear (or a fallback
    /// in-process write after a failed spawn) cannot be undone by
    /// a helper re-serving the old text.
    fn kill_clipboard_helpers(&self) {
        let pids: Vec<i32> = self
            .clipboard_helper_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for pid in pids {
            // SAFETY: plain kill(2) on a pid we spawned.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    fn with_x11<T>(&self, f: impl FnOnce(&X11Capture) -> T) -> Option<T> {
        let mut slot = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            // Failure is not cached (see the field doc), matching
            // `with_enigo`/`with_clipboard`. The connect warning
            // queues for the GUI under its own key, like theirs.
            match connect_x11() {
                Ok(capture) => {
                    *slot = Some(Some(capture));
                    // X11 enumeration/capture works again: the
                    // availability warnings re-arm.
                    self.forget_warning_keys(&["x11-capture-unavailable"]);
                    self.rearm_window_enumeration_warnings();
                }
                Err(warning) => {
                    if let Some(msg) = warning {
                        self.warn_backend("x11-capture-unavailable", msg);
                    }
                    return None;
                }
            }
        }
        slot.as_ref().and_then(|o| o.as_ref()).map(f)
    }

    /// Run `f` against the portal injector, establishing the
    /// session (consent dialog) on first use. `None` when the portal
    /// path is unavailable (warned once, cached) or the session was
    /// revoked mid-call — a revoke drops the cached session so the
    /// next command re-establishes it, normally silently via the
    /// restore token.
    fn with_portal<T>(
        &self,
        f: impl FnOnce(&mut PortalInjector) -> Result<T, String>,
    ) -> Option<T> {
        let mut slot = self.portal.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let token_path =
                crate::settings_store::config_dir().map(|d| d.join("wayland-portal-restore-token"));
            *slot = Some(match PortalInjector::connect(token_path) {
                Ok(injector) => {
                    self.forget_warning_keys(&["portal-injection"]);
                    // A re-established session granting a device
                    // the previous one lacked ends that partial-
                    // grant episode: if a later session drops it
                    // again, the warning fires afresh.
                    if injector.has_keyboard() {
                        self.forget_warning_keys(&["portal-injection-pointer-only"]);
                    }
                    if injector.has_pointer() {
                        self.forget_warning_keys(&["portal-injection-keyboard-only"]);
                    }
                    Some(injector)
                }
                Err(e) => {
                    self.warn_backend(
                        "portal-injection",
                        format!(
                            "Wayland portal input injection unavailable ({e}) — \
                             input commands will be no-ops; enable XWayland or \
                             use an X11 session for full function"
                        ),
                    );
                    None
                }
            });
        }
        let injector = slot.as_mut().and_then(|o| o.as_mut())?;
        match f(injector) {
            Ok(value) => {
                self.forget_warning_keys(&["portal-session-lost"]);
                Some(value)
            }
            Err(e) => {
                self.warn_backend(
                    "portal-session-lost",
                    format!(
                        "Wayland portal session lost ({e}) — will re-establish \
                         on the next input command"
                    ),
                );
                *slot = None;
                None
            }
        }
    }

    /// The already-established portal session, if any — for queries
    /// (cursor position, screen size) that must not trigger the
    /// consent dialog on their own.
    /// Primary monitor size (`Screen.PrimaryScreen.Bounds`):
    /// RandR primary CRTC on X11, first granted stream on the
    /// portal; root/union fallback inside each path.
    fn primary_screen_size(&self) -> (i32, i32) {
        if portal_enabled() {
            if let Some(size) = self
                .portal_if_established(|p| {
                    p.streams()
                        .iter()
                        .find(|s| s.has_geometry && s.width > 0 && s.height > 0)
                        .map(|s| (s.width, s.height))
                })
                .flatten()
            {
                return size;
            }
            let b = self.screen_bounds();
            return (b.width().max(0), b.height().max(0));
        }
        if let Some(size) = self.with_x11(|x| x.primary_size()).flatten() {
            return size;
        }
        let b = self.screen_bounds();
        (b.width().max(0), b.height().max(0))
    }

    fn portal_if_established<T>(&self, f: impl FnOnce(&PortalInjector) -> T) -> Option<T> {
        let slot = self.portal.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().and_then(|o| o.as_ref()).map(f)
    }

    /// Portal screen capture (Wayland-native): ensure the combined
    /// RemoteDesktop+ScreenCast session (consent dialog on first
    /// use, exactly like first injection — a FIND PIXEL macro must
    /// not silently no-op), then crop from the PipeWire stream's
    /// latest frame. Deny is cached by `with_portal`; a capture
    /// stream that dies (revoke, monitor gone, format refused) is
    /// cached dead for that session and never re-pops consent from
    /// a capture poll.
    fn portal_capture(&self, rect: Rect) -> Option<ScreenCapture> {
        let (session, stream) = self.with_portal(|p| {
            Ok::<_, String>((p.session_path().to_owned(), p.streams().first().copied()))
        })?;
        let mut slot = self
            .portal_capture
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_none_or(|s| s.session != session) {
            let capture = stream.and_then(|stream| self.start_portal_capture(stream));
            if capture.is_some() {
                self.forget_warning_keys(&["portal-capture", "portal-capture-dead"]);
            }
            if capture.is_none() {
                self.warn_backend(
                    "portal-capture",
                    "Wayland portal screen capture unavailable (no granted \
                     stream, PipeWire missing, or stream refused) — FIND/IF \
                     PIXEL/IMAGE will not match; enable XWayland or use an \
                     X11 session for full function"
                        .to_string(),
                );
            }
            *slot = Some(PortalCaptureSlot { session, capture });
        }
        let capture = slot.as_ref().and_then(|s| s.capture.as_ref())?;
        // First frame may need format negotiation; later captures
        // crop the cached frame immediately.
        let frame = capture.capture(rect, std::time::Duration::from_secs(3));
        if frame.is_some() {
            self.forget_warning_keys(&["portal-capture-dead"]);
        }
        frame
    }

    fn start_portal_capture(&self, stream: PortalStream) -> Option<PortalScreenCapture> {
        // Not `with_portal`: a failed OpenPipeWireRemote must not
        // drop the injection session with it.
        let fd = match self.portal_if_established(|p| p.open_pipewire_remote())? {
            Ok(fd) => fd,
            Err(e) => {
                self.warn_backend(
                    "portal-capture",
                    format!(
                        "Wayland portal screen capture unavailable \
                         (OpenPipeWireRemote failed: {e}) — FIND/IF \
                         PIXEL/IMAGE will not match"
                    ),
                );
                return None;
            }
        };
        match PortalScreenCapture::start(fd, stream) {
            Ok(capture) => Some(capture),
            Err(e) => {
                self.warn_backend(
                    "portal-capture",
                    format!(
                        "Wayland portal screen capture unavailable \
                         (PipeWire capture start failed: {e}) — FIND/IF \
                         PIXEL/IMAGE will not match"
                    ),
                );
                None
            }
        }
    }

    /// Portal capture status when capturing through PipeWire
    /// (starting/streaming/dead + last error), for diagnostics.
    pub fn portal_screen_capture_status(&self) -> Option<PortalScreenCaptureStatus> {
        let slot = self
            .portal_capture
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .and_then(|s| s.capture.as_ref())
            .map(|c| c.status())
    }

    /// Portal clipboard status on the established session, for
    /// diagnostics. `None` when no session is established (a
    /// status query must not pop the consent dialog).
    pub fn portal_clipboard_status(&self) -> Option<PortalClipboardStatus> {
        self.portal_if_established(|p| p.clipboard_status())
    }

    /// Clipboard through the portal session, establishing it
    /// (consent dialog) on first use exactly like first injection
    /// or capture — the Clipboard portal has no standalone
    /// session, so a clipboard-only macro pays the same one-time
    /// consent instead of silently no-opping. A clipboard failure
    /// (not enabled, read failed) warns once and degrades the
    /// command; it never drops the injection session, which is
    /// why the inner result is wrapped in `Ok` for `with_portal`.
    /// A portal clipboard operation landed: re-arm the
    /// portal-clipboard warning (its message embeds the OS
    /// error, so re-arm by key) so a later refusal warns
    /// again instead of staying latched for the host lifetime.
    fn forget_portal_clipboard_warning(&self) {
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget_key("portal-clipboard");
    }

    fn portal_clipboard_get_text(&self) -> Option<String> {
        match self.with_portal(|p| Ok::<_, String>(p.clipboard_get_text())) {
            // `Ok(None)` = session works, clipboard simply has no
            // text selection: empty-but-readable `Some("")` like
            // the other backends, so snapshot/restore round-trips
            // the empty state instead of leaking typed text.
            Some(Ok(text)) => {
                self.forget_portal_clipboard_warning();
                Some(text.unwrap_or_default())
            }
            Some(Err(e)) => {
                self.warn_backend(
                    "portal-clipboard",
                    format!(
                        "Wayland portal clipboard unavailable ({e}) — clipboard \
                         commands will be no-ops; enable XWayland or use an \
                         X11 session for full function"
                    ),
                );
                None
            }
            None => None,
        }
    }

    /// [`Self::portal_clipboard_get_text`] bounded to `max_bytes`:
    /// an oversize selection is `TooLarge` (the caller tells the
    /// user), not the unavailable-clipboard warning + `None` an
    /// over-cap drain used to collapse into.
    fn portal_clipboard_get_text_capped(&self, max_bytes: usize) -> ClipboardTextRead {
        match self.with_portal(|p| Ok::<_, String>(p.clipboard_get_text_capped(max_bytes))) {
            Some(Ok(ClipboardTextRead::Text(text))) => {
                self.forget_portal_clipboard_warning();
                ClipboardTextRead::Text(Some(text.unwrap_or_default()))
            }
            Some(Ok(read @ ClipboardTextRead::TooLarge)) => read,
            Some(Err(e)) => {
                self.warn_backend(
                    "portal-clipboard",
                    format!(
                        "Wayland portal clipboard unavailable ({e}) — clipboard \
                         commands will be no-ops; enable XWayland or use an \
                         X11 session for full function"
                    ),
                );
                ClipboardTextRead::Text(None)
            }
            None => ClipboardTextRead::Text(None),
        }
    }

    /// `report` queues the portal warning here (plain set); the
    /// fallible paths pass `false` and let the command/dance
    /// caller queue its own one-time warning, so one failure does
    /// not warn twice — the same split `portal_clipboard_clear`
    /// uses. `false` = the write did not land.
    fn portal_clipboard_set_text(&self, text: &str, report: bool) -> bool {
        match self.with_portal(|p| Ok::<_, String>(p.clipboard_set_text(text))) {
            Some(Ok(())) => {
                self.forget_portal_clipboard_warning();
                true
            }
            Some(Err(e)) => {
                if report {
                    self.warn_backend(
                        "portal-clipboard",
                        format!(
                            "Wayland portal clipboard unavailable ({e}) — clipboard \
                             commands will be no-ops; enable XWayland or use an \
                             X11 session for full function"
                        ),
                    );
                }
                false
            }
            // No session: `with_portal` already warned why.
            None => false,
        }
    }

    /// Shared set for the plain and fallible trait paths; see
    /// `portal_clipboard_set_text` for `report`. `false` = the
    /// write did not land (including no clipboard backend at
    /// all, which `with_clipboard`/`with_portal` already warned
    /// about — the same split `clipboard_clear_inner` uses).
    fn clipboard_set_text_inner(&self, text: &str, report: bool) -> bool {
        if portal_enabled() {
            return self.portal_clipboard_set_text(text, report);
        }
        // Helper first: its selection survives this process. The
        // new helper taking ownership makes any previous helper
        // exit on its own. In-process fallback is the old path.
        if self.spawn_clipboard_helper(text) {
            self.warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget_key("clipboard-set-failed");
            return true;
        }
        let result = self.with_clipboard(|c| c.set_text(text.to_owned()));
        let written = matches!(result, Some(Ok(())));
        if written && !report {
            // Fallible path: `report_clipboard_write` (which
            // re-arms on success) is skipped, so re-arm here.
            self.warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget_key("clipboard-set-failed");
        }
        if report {
            self.report_clipboard_write("clipboard-set-failed", "set", result);
        }
        written
    }

    /// `report` queues the portal warning here (plain clear);
    /// the fallible path passes `false` and lets the command
    /// caller queue its own one-time warning, so one failure
    /// does not warn twice. `false` = the clear did not land.
    fn portal_clipboard_clear(&self, report: bool) -> bool {
        match self.with_portal(|p| Ok::<_, String>(p.clipboard_clear())) {
            Some(Ok(())) => {
                self.forget_portal_clipboard_warning();
                true
            }
            Some(Err(e)) => {
                if report {
                    self.warn_backend(
                        "portal-clipboard",
                        format!(
                            "Wayland portal clipboard unavailable ({e}) — clipboard \
                             commands will be no-ops; enable XWayland or use an \
                             X11 session for full function"
                        ),
                    );
                }
                false
            }
            // No session: `with_portal` already warned why.
            None => false,
        }
    }

    /// Shared clear for the plain and fallible trait paths; see
    /// `portal_clipboard_clear` for `report`. `false` = the clear
    /// did not land (including no clipboard backend at all, which
    /// `with_clipboard`/`with_portal` already warned about — the
    /// same split `clipboard_try_set_text` uses).
    fn clipboard_clear_inner(&self, report: bool) -> bool {
        if portal_enabled() {
            return self.portal_clipboard_clear(report);
        }
        // An empty-text helper replaces the old owner and keeps a
        // clipboard manager from restoring the previous content
        // when this process exits. If no helper can run, kill any
        // serving helper first so its text cannot come back.
        if self.spawn_clipboard_helper("") {
            self.warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget_key("clipboard-clear-failed");
            return true;
        }
        self.kill_clipboard_helpers();
        let result = self.with_clipboard(|c| c.clear());
        let cleared = matches!(result, Some(Ok(())));
        if cleared && !report {
            self.warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget_key("clipboard-clear-failed");
        }
        if report {
            self.report_clipboard_write("clipboard-clear-failed", "clear", result);
        }
        cleared
    }
}

/// See `LinuxHost::portal_capture`.
struct PortalCaptureSlot {
    session: String,
    capture: Option<PortalScreenCapture>,
}

/// Whether portal paths (RemoteDesktop injection + PipeWire
/// capture + Clipboard, GlobalShortcuts hotkeys, InputCapture
/// recording)
/// should be used instead of X11:
/// by default exactly on
/// Wayland-native (where the X11 paths are no-ops);
/// `OPENRECORDER_WAYLAND_PORTAL=1` forces them in an XWayland
/// session too (reaches native windows, at the cost of the consent
/// dialogs), `=0` disables them everywhere.
fn portal_enabled() -> bool {
    portal_decision(
        std::env::var("OPENRECORDER_WAYLAND_PORTAL").ok().as_deref(),
        linux_session(),
    )
}

/// Whether the X11 clipboard change counter may be offered:
/// only when the clipboard itself is the X11 selection in a
/// real X11 session. The portal clipboard exposes no counter,
/// and under XWayland a native copy and a compositor-side
/// persist takeover both arrive as assertions by the bridge
/// window, so counting them would false-positive the TYPE
/// TEXT dance; those sessions keep the text-only checks.
fn clipboard_counter_enabled(portal: bool, session: LinuxSession) -> bool {
    !portal && session == LinuxSession::X11
}

/// Whether a checked key event can land on a portal session
/// with the given keyboard grant. Without the keyboard device
/// a press/press-release pair is known not to land (the caller
/// reports it, so e.g. the paste chord warns instead of TYPE
/// TEXT silently pasting nothing); a lone release is vacuous
/// because no press could have landed through this route.
fn portal_key_event_can_land(has_keyboard: bool, event: KeyboardEventType) -> bool {
    has_keyboard || event == KeyboardEventType::KeyUp
}

/// Whether a checked mouse event can land on a portal session
/// with the given pointer grant. Without the pointer device a
/// press/click/wheel step is known not to land (the caller
/// reports it and queues the partial-grant warning, so a plain
/// MOUSE command is not a silent no-op); a lone release is
/// vacuous because no press could have landed through this
/// route, as are the codes that inject nothing anywhere.
fn portal_mouse_event_can_land(has_pointer: bool, code: MouseEventCodes) -> bool {
    has_pointer
        || matches!(
            code,
            MouseEventCodes::LeftButtonUp
                | MouseEventCodes::RightButtonUp
                | MouseEventCodes::MiddleButtonUp
                | MouseEventCodes::Move
                | MouseEventCodes::Other(_)
        )
}

/// Warn-once key + message for a portal session granted only
/// one of the two input devices (connect accepts either alone),
/// mirroring the input-capture partial-grant warnings. Queued
/// when a command first needs the missing device — the plain
/// Keyboard/MOUSE/move paths discard the checked result, so
/// without this the degradation is a silent no-op. A full
/// grant (and the neither-granted case connect rejects) stays
/// silent here; the connect failure warning covers the latter.
fn portal_partial_grant_warning(
    has_keyboard: bool,
    has_pointer: bool,
) -> Option<(&'static str, &'static str)> {
    match (has_keyboard, has_pointer) {
        (false, true) => Some((
            "portal-injection-pointer-only",
            "Wayland portal granted pointer-only input injection — \
             keyboard commands will not land (including the TYPE \
             TEXT paste chord); enable XWayland or use an X11 \
             session for full function",
        )),
        (true, false) => Some((
            "portal-injection-keyboard-only",
            "Wayland portal granted keyboard-only input injection — \
             mouse move/button/wheel commands will not land; \
             enable XWayland or use an X11 session for full \
             function",
        )),
        _ => None,
    }
}

fn portal_decision(env: Option<&str>, session: LinuxSession) -> bool {
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "yes") => true,
        Some("0" | "false" | "no") => false,
        _ => session == LinuxSession::WaylandNative,
    }
}

/// One x11rb connection plus the root-window facts capture needs,
/// resolved once at connect time (root geometry/masks do not change
/// for the life of a connection in practice; a resize mid-macro is
/// picked up by the next host, same as enigo's cached display size).
struct X11Capture {
    conn: RustConnection,
    screen_num: usize,
    /// EWMH/ICCCM atoms for the window operations, interned once at
    /// connect. `None` (interning failed) disables window ops only;
    /// capture keeps working.
    atoms: Option<Atoms>,
    /// XFixes version negotiation succeeded at connect (the server
    /// rejects `GetCursorImageAndName` with a Request error until
    /// the client has queried the version). Gates `is_wait_cursor`.
    xfixes: bool,
}

/// Atoms the window operations need. Interned with
/// `only_if_exists = false` so a bare X server (Xvfb, no WM) still
/// resolves them — presence of the atoms says nothing about a WM;
/// that is detected per-call via `_NET_SUPPORTING_WM_CHECK`.
#[derive(Clone, Copy)]
struct Atoms {
    net_client_list: u32,
    net_client_list_stacking: u32,
    net_active_window: u32,
    net_wm_name: u32,
    utf8_string: u32,
    net_close_window: u32,
    net_moveresize_window: u32,
    net_wm_state: u32,
    net_wm_state_hidden: u32,
    net_wm_state_maximized_vert: u32,
    net_wm_state_maximized_horz: u32,
    net_wm_window_type: u32,
    net_wm_window_type_desktop: u32,
    net_wm_window_type_dock: u32,
    net_frame_extents: u32,
    net_wm_pid: u32,
    net_supporting_wm_check: u32,
    wm_protocols: u32,
    wm_delete_window: u32,
    wm_state: u32,
    wm_change_state: u32,
}

fn intern_atoms(conn: &RustConnection) -> Option<Atoms> {
    let one = |name: &str| -> Option<u32> {
        conn.intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    Some(Atoms {
        net_client_list: one("_NET_CLIENT_LIST")?,
        net_client_list_stacking: one("_NET_CLIENT_LIST_STACKING")?,
        net_active_window: one("_NET_ACTIVE_WINDOW")?,
        net_wm_name: one("_NET_WM_NAME")?,
        utf8_string: one("UTF8_STRING")?,
        net_close_window: one("_NET_CLOSE_WINDOW")?,
        net_moveresize_window: one("_NET_MOVERESIZE_WINDOW")?,
        net_wm_state: one("_NET_WM_STATE")?,
        net_wm_state_hidden: one("_NET_WM_STATE_HIDDEN")?,
        net_wm_state_maximized_vert: one("_NET_WM_STATE_MAXIMIZED_VERT")?,
        net_wm_state_maximized_horz: one("_NET_WM_STATE_MAXIMIZED_HORZ")?,
        net_wm_window_type: one("_NET_WM_WINDOW_TYPE")?,
        net_wm_window_type_desktop: one("_NET_WM_WINDOW_TYPE_DESKTOP")?,
        net_wm_window_type_dock: one("_NET_WM_WINDOW_TYPE_DOCK")?,
        net_frame_extents: one("_NET_FRAME_EXTENTS")?,
        net_wm_pid: one("_NET_WM_PID")?,
        net_supporting_wm_check: one("_NET_SUPPORTING_WM_CHECK")?,
        wm_protocols: one("WM_PROTOCOLS")?,
        wm_delete_window: one("WM_DELETE_WINDOW")?,
        wm_state: one("WM_STATE")?,
        wm_change_state: one("WM_CHANGE_STATE")?,
    })
}

/// `Err(Some(msg))` = `DISPLAY` is set but connecting failed; the
/// caller queues `msg` as a GUI warning. `Err(None)` = no
/// `DISPLAY` at all, already covered by the session diagnostic.
fn connect_x11() -> Result<X11Capture, Option<String>> {
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        warn_session_once();
        return Err(None);
    }
    match x11rb::connect(None) {
        Ok((conn, screen_num)) => {
            warn_session_once();
            let atoms = intern_atoms(&conn);
            let xfixes = {
                use x11rb::protocol::xfixes::ConnectionExt as _;
                conn.xfixes_query_version(5, 0)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some()
            };
            Ok(X11Capture {
                conn,
                screen_num,
                atoms,
                xfixes,
            })
        }
        Err(e) => Err(Some(format!(
            "cannot connect to X11 display ({e}){} — \
             Linux screen-capture commands will be no-ops",
            xwayland_hint()
        ))),
    }
}

impl X11Capture {
    /// Capture `rect` (global coords) via `GetImage(ZPixmap)` on the
    /// root window, clamped to the root bounds like the macOS
    /// monitor-union clamp; the returned origin is the clamped
    /// top-left, never silently shifted. `None` for inverted/empty
    /// rects, rects with no on-screen intersection, unsupported
    /// pixel formats, or any X11 error (a failed capture must route
    /// `get_pixel_color` to its sentinel, not invent black pixels).
    /// Root-window size — the full X11 virtual screen (union of all
    /// monitors; X11 root coordinates are always 0-origin). This,
    /// not enigo's `main_display()` (the first RandR *mode* in the
    /// resources list — one monitor's mode on a multi-monitor
    /// desktop, unrelated to the root or the primary output), is
    /// the searchable-screen extent: using the mode size clamped
    /// FIND PIXEL / default FIND+IF IMAGE regions to the first
    /// monitor and made explicit secondary-monitor pixel searches
    /// unmatchable even though capture itself covers the root.
    fn root_size(&self) -> Option<(i32, i32)> {
        let screen = self.conn.setup().roots.get(self.screen_num)?;
        let (w, h) = (
            i32::from(screen.width_in_pixels),
            i32::from(screen.height_in_pixels),
        );
        (w > 0 && h > 0).then_some((w, h))
    }

    /// Primary + active CRTC rects `(x, y, w, h)` via RandR
    /// (`GetOutputPrimary` -> its CRTC, plus every active CRTC).
    /// Shared by [`Self::primary_size`] / [`Self::primary_origin`]
    /// so size and origin always describe the same monitor.
    fn primary_crtc_rects(
        &self,
    ) -> Option<(Option<(i32, i32, i32, i32)>, Vec<(i32, i32, i32, i32)>)> {
        use x11rb::protocol::randr::ConnectionExt as _;
        let root = self.root()?;
        let crtc_rect = |crtc: u32| -> Option<(i32, i32, i32, i32)> {
            if crtc == 0 {
                return None;
            }
            let info = self.conn.randr_get_crtc_info(crtc, 0).ok()?.reply().ok()?;
            let (w, h) = (i32::from(info.width), i32::from(info.height));
            (w > 0 && h > 0).then_some((i32::from(info.x), i32::from(info.y), w, h))
        };
        let primary = self
            .conn
            .randr_get_output_primary(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.output)
            .filter(|o| *o != 0)
            .and_then(|output| {
                self.conn
                    .randr_get_output_info(output, 0)
                    .ok()?
                    .reply()
                    .ok()
            })
            .and_then(|info| crtc_rect(info.crtc));
        let active: Vec<(i32, i32, i32, i32)> = self
            .conn
            .randr_get_screen_resources_current(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|res| res.crtcs.iter().filter_map(|c| crtc_rect(*c)).collect())
            .unwrap_or_default();
        Some((primary, active))
    }

    /// Primary monitor size via RandR (`GetOutputPrimary` -> its
    /// CRTC), falling back to the first active CRTC, then the root.
    /// `Screen.PrimaryScreen.Bounds` semantics for UI placement /
    /// overlay sizing — distinct from the root union above.
    fn primary_size(&self) -> Option<(i32, i32)> {
        let (primary, active) = self.primary_crtc_rects()?;
        let sizes: Vec<(i32, i32)> = active.iter().map(|&(_, _, w, h)| (w, h)).collect();
        Some(primary_size_from(
            primary.map(|(_, _, w, h)| (w, h)),
            &sizes,
            self.root_size()?,
        ))
    }

    /// Primary monitor top-left in root coords — non-zero when a
    /// secondary sits left of / above the primary (the root origin
    /// is the union top-left). Same CRTC selection as
    /// [`Self::primary_size`]; (0,0) when RandR has nothing.
    fn primary_origin(&self) -> (i32, i32) {
        match self.primary_crtc_rects() {
            Some((primary, active)) => primary_origin_from(primary, &active),
            None => (0, 0),
        }
    }

    fn capture(&self, rect: Rect) -> Option<ScreenCapture> {
        // Geometric check: wrapping `width()` is positive for an
        // overflow-inverted region (`left + width` past i32::MAX).
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        let setup = self.conn.setup();
        let screen = setup.roots.get(self.screen_num)?;
        let clamped = clamp_to_root(
            rect,
            i32::from(screen.width_in_pixels),
            i32::from(screen.height_in_pixels),
        )?;
        if !capture_rect_within_limits(clamped) {
            return None;
        }
        let (w, h) = (clamped.width(), clamped.height());
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                screen.root,
                i16::try_from(clamped.left).ok()?,
                i16::try_from(clamped.top).ok()?,
                u16::try_from(w).ok()?,
                u16::try_from(h).ok()?,
                u32::MAX, // all planes
            )
            .ok()?
            .reply()
            .ok()?;
        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == reply.depth)?;
        let masks = visual_masks(screen, reply.depth, reply.visual)?;
        let rgb24 = zpixmap_to_rgb24(
            &reply.data,
            w as usize,
            h as usize,
            format.bits_per_pixel,
            format.scanline_pad,
            setup.image_byte_order == ImageOrder::LSB_FIRST,
            masks,
        )?;
        Some(ScreenCapture {
            origin_x: clamped.left,
            origin_y: clamped.top,
            image: ScreenCaptureRgb24 {
                width: w,
                height: h,
                rgb24,
            },
        })
    }
}

// ---- window operations (EWMH primary, ICCCM/plain-X fallback) ----
//
// Semantics mirror the Windows backend (the reference): titled
// top-level windows only, desktop/taskbar analogues excluded,
// `window_exists` matches `GetDesktopWindowsTitles` style
// (Trim-equality + Like, invalid regex = false), and
// close/switch/move/info use the `GetHWndByCaption` matcher
// (case-insensitive full-match + Like, or IgnoreCase regex; an
// invalid regex panics like the specified `Regex.IsMatch` throw, a
// .NET-only-but-unevaluatable pattern logs and matches nothing).
// One ordering difference: `_NET_CLIENT_LIST` is bottom-to-top
// stacking order, so "last match wins" (the Windows enum
// overwrite) selects the TOPMOST match here, where
// `EnumDesktopWindows`' top-down order makes it the bottommost —
// topmost is also what the macOS first-match scan returns.
//
// With a WM, requests go through EWMH client messages to the root
// (`_NET_CLOSE_WINDOW`, `_NET_ACTIVE_WINDOW`, `_NET_WM_STATE`,
// `_NET_MOVERESIZE_WINDOW`, ICCCM `WM_CHANGE_STATE` to iconify).
// Without one (Xvfb, bare X) the same operations fall back to
// direct X requests: `WM_DELETE_WINDOW` protocol message,
// map/raise/`SetInputFocus`, `ConfigureWindow`, unmap to
// "minimize". Enumeration likewise falls back from
// `_NET_CLIENT_LIST` to the root's mapped, non-override-redirect
// children. Wayland-native windows stay unreachable (BJ1).

impl X11Capture {
    fn root(&self) -> Option<u32> {
        self.conn.setup().roots.get(self.screen_num).map(|s| s.root)
    }

    /// Checked property read: `Ok(None)` = the property is
    /// absent, or the window died mid-scan (`BadWindow` — the
    /// window is gone, so excluding it is correct, not an
    /// incomplete list); `Err(detail)` = the read genuinely
    /// failed (bad atom, lost connection), so whatever list
    /// the caller builds from it may be incomplete.
    fn prop_checked_capped(
        &self,
        window: u32,
        atom: u32,
        max_units: u32,
    ) -> Result<Option<(u32, u8, Vec<u8>)>, String> {
        let reply = match x11_reply(self.conn.get_property(
            false,
            window,
            atom,
            AtomEnum::ANY,
            0,
            max_units,
        )) {
            Ok(reply) => reply,
            Err(None) => return Ok(None),
            Err(Some(detail)) => return Err(detail),
        };
        Ok((reply.type_ != 0).then_some((reply.type_, reply.format, reply.value)))
    }

    /// Title property value. The budget is twice the worst-case
    /// UTF-8 size of a title at the shared character bound
    /// (4 bytes per character), so the character that ends a
    /// bounded title is always read whole — the fetch limit can
    /// never split it and turn it into a replacement character.
    /// The server only returns as many bytes as the property
    /// actually holds, so ordinary titles cost no extra traffic.
    fn prop_title_checked(
        &self,
        window: u32,
        atom: u32,
    ) -> Result<Option<(u32, u8, Vec<u8>)>, String> {
        const TITLE_PROP_MAX_UNITS: u32 = (super::window_title::MAX_WINDOW_TITLE_CHARS as u32) * 2;
        self.prop_checked_capped(window, atom, TITLE_PROP_MAX_UNITS)
    }

    /// Format-32 property values keeping the failure signal
    /// (see [`Self::prop_checked_capped`]). The 1024-unit
    /// budget is far beyond any client list / state property
    /// we honour. A present property in another format is
    /// malformed (every property read here is CARD32 by
    /// spec): it travels as a failure instead of collapsing
    /// into an empty value list indistinguishable from a
    /// present-but-empty property.
    fn prop_u32s_checked(&self, window: u32, atom: u32) -> Result<Option<Vec<u32>>, String> {
        match self.prop_checked_capped(window, atom, 1024)? {
            None => Ok(None),
            Some((_, 32, value)) => Ok(Some(parse_u32s(&value, 32))),
            Some((_, format, _)) => Err(format!("malformed property format {format}, expected 32")),
        }
    }

    /// True when an EWMH WM is actually running: the root's
    /// `_NET_SUPPORTING_WM_CHECK` names a window that carries the
    /// same property pointing at itself (a stale property left by
    /// a dead WM fails the second check). A failed read is not
    /// "no WM": the caller still runs its direct-X11 fallback
    /// (its requests are real), but the failure travels with
    /// the answer so the fallback is not silent — under a WM
    /// that is actually running, direct requests may be
    /// overridden or ignored. An absent property, a stale
    /// check window, and a check window that died are clean
    /// no-WM answers.
    fn has_wm_checked(&self, atoms: &Atoms) -> (bool, Option<String>) {
        let Some(root) = self.root() else {
            return (false, None);
        };
        let check = match self.prop_u32s_checked(root, atoms.net_supporting_wm_check) {
            Ok(values) => values.and_then(|v| v.first().copied()),
            Err(detail) => {
                return (
                    false,
                    Some(format!("reading _NET_SUPPORTING_WM_CHECK failed: {detail}")),
                );
            }
        };
        let Some(check) = check.filter(|w| *w != 0) else {
            return (false, None);
        };
        match self.prop_u32s_checked(check, atoms.net_supporting_wm_check) {
            Ok(values) => (values.and_then(|v| v.first().copied()) == Some(check), None),
            Err(detail) => (
                false,
                Some(format!("reading _NET_SUPPORTING_WM_CHECK failed: {detail}")),
            ),
        }
    }

    /// Window title keeping the failure signal: a failed
    /// `_NET_WM_NAME` read falls back to `WM_NAME` (which may
    /// carry a different, staler title) and a failed `WM_NAME`
    /// read drops the window — both travel as `Some(detail)`
    /// instead of silently shrinking or renaming the list. An
    /// absent/empty title and a window that died mid-scan are
    /// clean exclusions.
    fn title_of_checked(&self, atoms: &Atoms, window: u32) -> (Option<String>, Option<String>) {
        let mut failure = None;
        match self.prop_title_checked(window, atoms.net_wm_name) {
            Ok(Some((type_, _, value))) => {
                if let Some(t) = decode_title(&value, type_ == atoms.utf8_string) {
                    return (Some(t), None);
                }
            }
            Ok(None) => {}
            Err(detail) => {
                failure = Some(format!("reading a window title failed: {detail}"));
            }
        }
        match self.prop_title_checked(window, u32::from(AtomEnum::WM_NAME)) {
            Ok(Some((_, _, value))) => (decode_title(&value, false), failure),
            Ok(None) => (None, failure),
            Err(detail) => (
                None,
                Some(failure.unwrap_or_else(|| format!("reading a window title failed: {detail}"))),
            ),
        }
    }

    /// Desktop/dock windows — the Progman/`Shell_TrayWnd`
    /// analogue the Windows enum excludes — keeping the
    /// failure signal: a failed type read keeps the window
    /// listed (it may be a desktop/dock that should have been
    /// excluded), so the failure travels with the list.
    fn is_desktop_or_dock_checked(&self, atoms: &Atoms, window: u32) -> (bool, Option<String>) {
        match self.prop_u32s_checked(window, atoms.net_wm_window_type) {
            Ok(types) => (
                types.is_some_and(|types| {
                    types.contains(&atoms.net_wm_window_type_desktop)
                        || types.contains(&atoms.net_wm_window_type_dock)
                }),
                None,
            ),
            Err(detail) => (
                false,
                Some(format!("reading a window type failed: {detail}")),
            ),
        }
    }

    /// Titled top-level windows as `(window, title)`, stacking
    /// order bottom-to-top, plus the first enumeration failure
    /// when the list may be incomplete. `_NET_CLIENT_LIST_STACKING`
    /// when a WM publishes it (includes minimized windows, like
    /// `EnumDesktopWindows` + `IsWindowVisible` seeing iconic
    /// ones); `_NET_CLIENT_LIST` alone is mapping order, not
    /// stacking, so it is only a fallback — with it, the
    /// last-match title lookup would pick the most recently
    /// mapped same-titled window instead of the topmost one.
    /// Without either list, the root's mapped
    /// non-override-redirect children (no WM = no iconic state,
    /// unmapped means hidden; `query_tree` children are stacking
    /// order).
    ///
    /// A failed client-list read is not "no WM": the fallback
    /// still runs (its windows are real), but the failure
    /// travels with the list, as do a failed `query_tree` and
    /// per-window attribute/type/title read failures — match
    /// and no-match conclusions from such a list must not be
    /// silent. A window that died mid-scan (`BadWindow`) is a
    /// clean exclusion, not a failure: it no longer exists, so
    /// the list is not incomplete for it.
    fn list_windows_checked(&self) -> (Vec<(u32, String)>, Option<String>) {
        let (Some(atoms), Some(root)) = (self.atoms, self.root()) else {
            return (Vec::new(), None);
        };
        let mut failure: Option<String> = None;
        let mut note = |detail: String| {
            if failure.is_none() {
                failure = Some(detail);
            }
        };
        let stacking = match self.prop_u32s_checked(root, atoms.net_client_list_stacking) {
            Ok(list) => list,
            Err(detail) => {
                note(format!(
                    "reading _NET_CLIENT_LIST_STACKING failed: {detail}"
                ));
                None
            }
        };
        let client_list = match self.prop_u32s_checked(root, atoms.net_client_list) {
            Ok(list) => list,
            Err(detail) => {
                note(format!("reading _NET_CLIENT_LIST failed: {detail}"));
                None
            }
        };
        let wm_list = wm_window_candidates(stacking, client_list);
        let (candidates, from_client_list) = match wm_list {
            Some(list) => (list, true),
            None => (
                match x11_reply(self.conn.query_tree(root)) {
                    Ok(reply) => reply.children,
                    Err(detail) => {
                        note(format!(
                            "querying the root window tree failed: {}",
                            detail.unwrap_or_else(|| "BadWindow".to_string())
                        ));
                        Vec::new()
                    }
                },
                false,
            ),
        };
        let mut out = Vec::new();
        for window in candidates {
            if window == 0 || window == root {
                continue;
            }
            if !from_client_list {
                let attrs = match x11_reply(self.conn.get_window_attributes(window)) {
                    Ok(attrs) => attrs,
                    // Died mid-scan: clean exclusion.
                    Err(None) => continue,
                    Err(Some(detail)) => {
                        note(format!("reading window attributes failed: {detail}"));
                        continue;
                    }
                };
                if attrs.override_redirect {
                    continue;
                }
                if attrs.map_state != MapState::VIEWABLE {
                    // Unmapped normally means hidden (`SW_HIDE` —
                    // excluded, like the Windows enum), EXCEPT an
                    // iconic window: `EnumDesktopWindows` +
                    // `IsWindowVisible` still sees minimized
                    // windows, and with a WM `_NET_CLIENT_LIST`
                    // carries them too. Without a WM our own
                    // minimize unmaps the window and stamps ICCCM
                    // `WM_STATE = IconicState` (see
                    // `set_window_state`); keep those listed so
                    // EXISTS/WAIT still see them and SWITCH/MOVE/
                    // CLOSE can find and restore them instead of
                    // the window vanishing from every command.
                    let iconic = match self.prop_u32s_checked(window, atoms.wm_state) {
                        Ok(state) => {
                            state.and_then(|v| v.first().copied()) == Some(WM_STATE_ICONIC)
                        }
                        Err(detail) => {
                            note(format!("reading a window state failed: {detail}"));
                            false
                        }
                    };
                    if !iconic {
                        continue;
                    }
                }
            }
            let (desktop_or_dock, type_failure) = self.is_desktop_or_dock_checked(&atoms, window);
            if let Some(detail) = type_failure {
                note(detail);
            }
            if desktop_or_dock {
                continue;
            }
            let (title, title_failure) = self.title_of_checked(&atoms, window);
            if let Some(detail) = title_failure {
                note(detail);
            }
            if let Some(title) = title {
                out.push((window, title));
            }
        }
        (out, failure)
    }

    /// `GetHWndByCaption` analogue: last match in enumeration
    /// order wins (topmost here — see the module note above).
    /// `(match, failure)`: a match collected before enumeration
    /// failed partway is still returned, with the failure so
    /// the caller warns once instead of acting silently on a
    /// match that may not be the last one; no match plus a
    /// failure is the caption never being (fully) searched,
    /// distinct from a clean not-found `(None, None)`. A stop
    /// landing during enumeration is `(None, None)`: the
    /// aborted command performs no window op and raises no
    /// warning.
    fn find_window_checked(
        &self,
        title: &str,
        treat_as_regex: bool,
        warn: crate::dotnet_regex::RegexWarningSink<'_>,
        is_stopped: &dyn Fn() -> bool,
    ) -> (Option<u32>, Option<String>) {
        let matcher = super::windows_pure::build_matcher(title, treat_as_regex);
        let (windows, failure) = self.list_windows_checked();
        if matcher.invalid_regex && !windows.is_empty() && !is_stopped() {
            // `Regex.IsMatch` throws on the first titled window;
            // surface it for the playback engine's `catch_unwind`,
            // exactly like the Windows backend.
            panic!("parsing \"{title}\": Invalid pattern");
        }
        if is_stopped() {
            // Stop landed during enumeration: no match, so the
            // caller performs no window op after the abort (and
            // an invalid pattern stays silent instead of popping
            // the error dialog for the aborted command). An
            // enumeration failure racing the stop stays silent
            // too.
            return (None, None);
        }
        if matcher.unsupported_dotnet {
            // No match; the command layer queues the warn-once GUI
            // warning (this used to log to stderr on every call —
            // twice per MOVE WINDOW). An enumeration failure
            // still travels: the caption was not fully searched
            // either way.
            return (None, failure);
        }
        let found = windows
            .into_iter()
            .rev()
            .find(|(_, t)| matcher.is_match_warned(t, warn))
            .map(|(w, _)| w);
        (found, failure)
    }

    /// Foreground window keeping the failure signal:
    /// `_NET_ACTIVE_WINDOW` when a WM maintains it, else the
    /// input-focus window walked up to the top-level child of
    /// root. `(None, None)` = no foreground window (focus is
    /// root/None/PointerRoot), the `HWND 0` case;
    /// a failed `_NET_ACTIVE_WINDOW` read falls back to the
    /// input focus (which a WM may keep distinct from the
    /// active window), and a failed focus/tree read means the
    /// foreground window could not be determined at all —
    /// neither may collapse into a silent "not in focus". A
    /// stale active window or focus window that died is a
    /// clean fallback, not a failure.
    fn foreground_window_checked(&self) -> (Option<u32>, Option<String>) {
        let (Some(atoms), Some(root)) = (self.atoms, self.root()) else {
            return (None, None);
        };
        let mut failure: Option<String> = None;
        match self.prop_u32s_checked(root, atoms.net_active_window) {
            Ok(active) => {
                if let Some(active) = active
                    .and_then(|v| v.first().copied())
                    .filter(|w| *w != 0 && *w != root)
                {
                    // Stale property naming a dead window must
                    // not win over the real focus.
                    match x11_reply(self.conn.get_window_attributes(active)) {
                        Ok(_) => return (Some(active), None),
                        Err(None) => {}
                        Err(Some(detail)) => {
                            failure = Some(format!("checking the active window failed: {detail}"));
                        }
                    }
                }
            }
            Err(detail) => {
                failure = Some(format!("reading _NET_ACTIVE_WINDOW failed: {detail}"));
            }
        }
        let focus = match x11_reply(self.conn.get_input_focus()) {
            Ok(reply) => reply.focus,
            Err(detail) => {
                return (
                    None,
                    Some(failure.unwrap_or_else(|| {
                        format!(
                            "reading the input focus failed: {}",
                            detail.unwrap_or_else(|| "BadWindow".to_string())
                        )
                    })),
                );
            }
        };
        if focus == 0 || focus == 1 || focus == root {
            return (None, failure); // None / PointerRoot / root itself
        }
        let mut window = focus;
        for _ in 0..32 {
            let tree = match x11_reply(self.conn.query_tree(window)) {
                Ok(tree) => tree,
                // The focus window died mid-walk: no foreground
                // window to report, cleanly.
                Err(None) => return (None, failure),
                Err(Some(detail)) => {
                    return (
                        None,
                        Some(failure.unwrap_or_else(|| {
                            format!("walking to the top-level window failed: {detail}")
                        })),
                    );
                }
            };
            if tree.parent == root || tree.parent == 0 {
                return (Some(window), failure);
            }
            window = tree.parent;
        }
        (
            None,
            Some(failure.unwrap_or_else(|| {
                "the input-focus window's ancestry is too deep to walk".to_string()
            })),
        )
    }

    /// `GetWindowRect` analogue keeping the failure signal:
    /// client geometry translated to root coordinates, expanded
    /// by the border and by `_NET_FRAME_EXTENTS` so the rect
    /// covers the WM frame like the Windows rect does. Without
    /// extents (no WM) it is the exact window rect.
    /// `Ok(None)` = the window died before its geometry could
    /// be read; `Err(detail)` = the geometry/translation read
    /// genuinely failed, or the window sits on a different X
    /// screen than this connection's (its position is not in
    /// this root's coordinate space, so no rect here can
    /// describe it — reachable via input focus on another
    /// screen); a failed or present-but-malformed
    /// frame-extents read still returns the client rect, with
    /// the failure alongside — it may be missing the WM
    /// frame, so it must not pass as the frame-inclusive rect
    /// silently. Absent extents (no WM) are clean.
    fn rect_of_checked(&self, window: u32) -> Result<Option<(Rect, Option<String>)>, String> {
        let Some(root) = self.root() else {
            return Ok(None);
        };
        let geo = match x11_reply(self.conn.get_geometry(window)) {
            Ok(geo) => geo,
            Err(None) => return Ok(None),
            Err(Some(detail)) => {
                return Err(format!("reading the window geometry failed: {detail}"));
            }
        };
        let origin = match x11_reply(self.conn.translate_coordinates(window, root, 0, 0)) {
            Ok(origin) => origin,
            Err(None) => return Ok(None),
            Err(Some(detail)) => {
                return Err(format!("reading the window position failed: {detail}"));
            }
        };
        let (origin_x, origin_y) =
            translated_window_origin(origin.same_screen, origin.dst_x, origin.dst_y)
                .map_err(|detail| format!("reading the window position failed: {detail}"))?;
        let border = i32::from(geo.border_width);
        let mut rect = Rect::new(
            origin_x - border,
            origin_y - border,
            origin_x + i32::from(geo.width) + border,
            origin_y + i32::from(geo.height) + border,
        );
        let mut failure = None;
        if let Some(atoms) = self.atoms {
            match self.prop_u32s_checked(window, atoms.net_frame_extents) {
                Ok(Some(ext)) if ext.len() >= 4 => {
                    rect = apply_frame_extents(rect, [ext[0], ext[1], ext[2], ext[3]]);
                }
                Ok(Some(ext)) => {
                    failure = Some(format!(
                        "reading _NET_FRAME_EXTENTS failed: malformed \
                         value ({} of 4 values)",
                        ext.len()
                    ));
                }
                Ok(None) => {}
                Err(detail) => {
                    failure = Some(format!("reading _NET_FRAME_EXTENTS failed: {detail}"));
                }
            }
        }
        Ok(Some((rect, failure)))
    }

    /// Stored state codes keeping the failure signal: 1
    /// minimized, 2 maximized, else 0 —
    /// `_NET_WM_STATE_HIDDEN` / ICCCM `WM_STATE` iconic first
    /// (a minimized maximized window reports minimized, like
    /// `GetWindowPlacement.showCmd`), maximized needs both
    /// axes. A failed read defaults only its own leg (the
    /// other may still prove minimized/maximized), but the
    /// failure travels: a defaulted Normal must not pass as a
    /// read Normal. Absent properties are a clean Normal.
    fn state_of_checked(&self, window: u32) -> (i32, Option<String>) {
        let Some(atoms) = self.atoms else {
            return (0, None);
        };
        let mut failure = None;
        let states = match self.prop_u32s_checked(window, atoms.net_wm_state) {
            Ok(states) => states.unwrap_or_default(),
            Err(detail) => {
                failure = Some(format!("reading _NET_WM_STATE failed: {detail}"));
                Vec::new()
            }
        };
        let iconic = match self.prop_u32s_checked(window, atoms.wm_state) {
            Ok(state) => state.and_then(|v| v.first().copied()) == Some(WM_STATE_ICONIC),
            Err(detail) => {
                if failure.is_none() {
                    failure = Some(format!("reading WM_STATE failed: {detail}"));
                }
                false
            }
        };
        (
            window_state_code(
                states.contains(&atoms.net_wm_state_hidden),
                states.contains(&atoms.net_wm_state_maximized_vert),
                states.contains(&atoms.net_wm_state_maximized_horz),
                iconic,
            ),
            failure,
        )
    }

    /// Window enumeration/ops need the interned atoms and a root
    /// window. Without them every lookup came back empty and
    /// every op silently did nothing, indistinguishable from
    /// "window not found" — callers warn unavailable instead.
    fn window_ops_available(&self) -> bool {
        self.atoms.is_some() && self.root().is_some()
    }

    fn send_client_message(
        &self,
        destination: u32,
        window: u32,
        type_: u32,
        data: [u32; 5],
        mask: EventMask,
    ) -> Result<(), String> {
        let event = ClientMessageEvent {
            response_type: 33, // ClientMessage
            format: 32,
            sequence: 0,
            window,
            type_,
            data: data.into(),
        };
        // Checked: an unchecked request's error (target window
        // died between enumeration and the op, connection lost)
        // was discarded, so CLOSE/SWITCH/MOVE silently did
        // nothing while playback carried on — the Windows/macOS
        // backends warn once for the same refusal.
        check_void(self.conn.send_event(false, destination, mask, event))
    }

    /// EWMH request to the WM via the root window.
    fn send_to_wm(&self, window: u32, type_: u32, data: [u32; 5]) -> Result<(), String> {
        let root = self.root().ok_or("no root window")?;
        self.send_client_message(
            root,
            window,
            type_,
            data,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        )
    }

    fn close_window(&self, window: u32) -> WindowOpResult {
        let Some(atoms) = self.atoms else {
            return (Err("window operations unavailable".to_string()), None);
        };
        let (wm, routing_failure) = self.has_wm_checked(&atoms);
        let result = if wm {
            // _NET_CLOSE_WINDOW: [timestamp, source indication, ..]
            self.send_to_wm(window, atoms.net_close_window, [0, 1, 0, 0, 0])
        } else {
            // ICCCM polite close, the WM_CLOSE analogue. Sent
            // whether or not WM_PROTOCOLS lists it — an app that
            // does not support it ignores it, like a Win32 app
            // ignoring WM_CLOSE.
            self.send_client_message(
                window,
                window,
                atoms.wm_protocols,
                [atoms.wm_delete_window, 0, 0, 0, 0],
                EventMask::NO_EVENT,
            )
        };
        (result, routing_failure)
    }

    /// Stamp ICCCM `WM_STATE` (`[state, icon-window]`) — only on the
    /// no-WM path, where nobody else maintains it: minimize stamps
    /// IconicState so `list_windows` keeps the unmapped window
    /// listed (Windows iconic semantics), and every restore path
    /// stamps NormalState back. With a WM the property is the WM's
    /// to write and is never touched here.
    fn stamp_wm_state(&self, atoms: &Atoms, window: u32, state: u32) -> Result<(), String> {
        use x11rb::protocol::xproto::PropMode;
        let bytes: Vec<u8> = [state, 0].iter().flat_map(|v| v.to_ne_bytes()).collect();
        check_void(self.conn.change_property(
            PropMode::REPLACE,
            window,
            atoms.wm_state,
            atoms.wm_state,
            32,
            2,
            &bytes,
        ))
    }

    fn switch_to_window(&self, window: u32) -> WindowOpResult {
        let Some(atoms) = self.atoms else {
            return (Err("window operations unavailable".to_string()), None);
        };
        let (wm, routing_failure) = self.has_wm_checked(&atoms);
        let result = if wm {
            // _NET_ACTIVE_WINDOW: [source, timestamp, active, ..];
            // the WM restores iconic windows on this request, the
            // SW_RESTORE-when-iconic leg of the Windows switch.
            self.send_to_wm(window, atoms.net_active_window, [1, 0, 0, 0, 0])
        } else {
            // Attempt every leg, report the first refusal: a
            // failed stamp must not skip the map/focus that
            // actually surfaces the window.
            let mut result = self.stamp_wm_state(&atoms, window, WM_STATE_NORMAL);
            result = first_error(result, check_void(self.conn.map_window(window)));
            result = first_error(
                result,
                check_void(self.conn.configure_window(
                    window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )),
            );
            first_error(
                result,
                check_void(self.conn.set_input_focus(
                    InputFocus::PARENT,
                    window,
                    x11rb::CURRENT_TIME,
                )),
            )
        };
        (result, routing_failure)
    }

    fn set_window_state(&self, window: u32, state: i32) -> WindowOpResult {
        let Some(atoms) = self.atoms else {
            return (Err("window operations unavailable".to_string()), None);
        };
        let (wm, routing_failure) = self.has_wm_checked(&atoms);
        let result = match state {
            1 => {
                if wm {
                    // ICCCM WM_CHANGE_STATE -> IconicState.
                    self.send_to_wm(window, atoms.wm_change_state, [3, 0, 0, 0, 0])
                } else {
                    let result = self.stamp_wm_state(&atoms, window, WM_STATE_ICONIC);
                    first_error(result, check_void(self.conn.unmap_window(window)))
                }
            }
            2 => {
                if wm {
                    self.send_to_wm(
                        window,
                        atoms.net_wm_state,
                        net_wm_state_data(
                            1,
                            atoms.net_wm_state_maximized_vert,
                            atoms.net_wm_state_maximized_horz,
                        ),
                    )
                } else if let Some(screen) = self.conn.setup().roots.get(self.screen_num) {
                    let mut result = self.stamp_wm_state(&atoms, window, WM_STATE_NORMAL);
                    result = first_error(result, check_void(self.conn.map_window(window)));
                    first_error(
                        result,
                        check_void(
                            self.conn.configure_window(
                                window,
                                &ConfigureWindowAux::new()
                                    .x(0)
                                    .y(0)
                                    .width(u32::from(screen.width_in_pixels))
                                    .height(u32::from(screen.height_in_pixels)),
                            ),
                        ),
                    )
                } else {
                    Err("no root window".to_string())
                }
            }
            _ => {
                let mut result = if wm {
                    let result = self.send_to_wm(
                        window,
                        atoms.net_wm_state,
                        net_wm_state_data(0, atoms.net_wm_state_hidden, 0),
                    );
                    first_error(
                        result,
                        self.send_to_wm(
                            window,
                            atoms.net_wm_state,
                            net_wm_state_data(
                                0,
                                atoms.net_wm_state_maximized_vert,
                                atoms.net_wm_state_maximized_horz,
                            ),
                        ),
                    )
                } else {
                    self.stamp_wm_state(&atoms, window, WM_STATE_NORMAL)
                };
                result = first_error(result, check_void(self.conn.map_window(window)));
                result
            }
        };
        (result, routing_failure)
    }

    fn move_resize(&self, window: u32, rect: Rect) -> WindowOpResult {
        let Some(atoms) = self.atoms else {
            return (Err("window operations unavailable".to_string()), None);
        };
        let (wm, routing_failure) = self.has_wm_checked(&atoms);
        let result = if wm {
            self.send_to_wm(window, atoms.net_moveresize_window, moveresize_data(rect))
        } else {
            let mut result = self.stamp_wm_state(&atoms, window, WM_STATE_NORMAL);
            result = first_error(result, check_void(self.conn.map_window(window)));
            first_error(
                result,
                check_void(
                    self.conn.configure_window(
                        window,
                        &ConfigureWindowAux::new()
                            .x(clamp_x11_coord(rect.left))
                            .y(clamp_x11_coord(rect.top))
                            .width(clamp_x11_size(rect.width()))
                            .height(clamp_x11_size(rect.height())),
                    ),
                ),
            )
        };
        (result, routing_failure)
    }
}

/// Window candidates from the WM's root lists, bottom-to-top.
/// `_NET_CLIENT_LIST_STACKING` carries the stacking order the
/// last-match title lookup relies on (topmost same-titled window
/// wins); `_NET_CLIENT_LIST` is mapping order and only fills in
/// windows a stale stacking list missed (placed at the bottom,
/// so they never shadow a stacked window) or stands alone when
/// the WM publishes no stacking list. `None` = neither property
/// present, so the caller falls back to the root's children; a
/// present-but-empty list is the WM asserting no managed
/// windows and does not resurrect unmanaged ones.
fn wm_window_candidates(
    stacking: Option<Vec<u32>>,
    client_list: Option<Vec<u32>>,
) -> Option<Vec<u32>> {
    match (stacking, client_list) {
        (None, None) => None,
        (Some(stacking), client_list) if !stacking.is_empty() => {
            let mut out: Vec<u32> = client_list
                .unwrap_or_default()
                .into_iter()
                .filter(|w| !stacking.contains(w))
                .collect();
            out.extend(stacking);
            Some(out)
        }
        (_, Some(client_list)) if !client_list.is_empty() => Some(client_list),
        (Some(_), _) | (_, Some(_)) => Some(Vec::new()),
    }
}

/// Title bytes -> `String`: UTF-8 for `_NET_WM_NAME`, Latin-1 for
/// the ICCCM `WM_NAME` STRING type (COMPOUND_TEXT is approximated
/// the same way — its escape sequences survive as visible junk
/// rather than dropping the window). Trailing NULs stripped,
/// empty = no title, length bounded by the rule every backend
/// shares (`window_title::bound_window_title`).
fn decode_title(bytes: &[u8], utf8: bool) -> Option<String> {
    let bytes = match bytes.iter().rposition(|b| *b != 0) {
        Some(end) => &bytes[..=end],
        None => return None,
    };
    let title: String = if utf8 {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        bytes.iter().map(|b| char::from(*b)).collect()
    };
    let title = super::window_title::bound_window_title(title);
    (!title.is_empty()).then_some(title)
}

/// Format-32 property payload as CARD32s (native byte order, the
/// order x11rb hands property data back in). Other formats yield
/// nothing — every property read here is format 32 by spec.
fn parse_u32s(value: &[u8], format: u8) -> Vec<u32> {
    if format != 32 {
        return Vec::new();
    }
    value
        .chunks_exact(4)
        .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn window_state_code(
    hidden: bool,
    maximized_vert: bool,
    maximized_horz: bool,
    iconic: bool,
) -> i32 {
    if hidden || iconic {
        1
    } else if maximized_vert && maximized_horz {
        2
    } else {
        0
    }
}

/// `_NET_WM_STATE` client-message payload: action 0=remove,
/// 1=add, 2=toggle; up to two state atoms; source 1 = application.
fn net_wm_state_data(action: u32, first: u32, second: u32) -> [u32; 5] {
    [action, first, second, 1, 0]
}

/// `_NET_MOVERESIZE_WINDOW` payload: NorthWest gravity, x/y/w/h
/// all present, source = application. Note the EWMH size is the
/// client size while `rect` is frame-inclusive (the Windows
/// `SetWindowPos` rect) — WMs differ on frame accounting here,
/// so the frame-extent difference is a documented approximation,
/// not silently exact.
/// ICCCM `WM_STATE` values (the state word of `[state, icon]`).
const WM_STATE_NORMAL: u32 = 1;
const WM_STATE_ICONIC: u32 = 3;

/// X11 geometry is INT16 coordinates / CARD16 sizes on the wire:
/// `ConfigureWindow` silently TRUNCATES wider values (a MOVE WINDOW
/// width of 2_000_000_000 from a hand-edited file landed as 37888,
/// x=70000 as 4464). Clamp to the representable range instead —
/// the window ends up as large / as far as X11 allows, never at a
/// wrapped-around size or position.
fn clamp_x11_coord(v: i32) -> i32 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX))
}

fn clamp_x11_size(v: i32) -> u32 {
    v.clamp(1, i32::from(u16::MAX)) as u32
}

/// Checked form of a void X11 request: surface the server's
/// refusal (dead window, lost connection) instead of discarding
/// it like the unchecked form does.
fn check_void(
    cookie: Result<x11rb::cookie::VoidCookie<'_, RustConnection>, x11rb::errors::ConnectionError>,
) -> Result<(), String> {
    cookie
        .map_err(|e| e.to_string())?
        .check()
        .map_err(|e| e.to_string())
}

/// X11 error codes meaning the named window no longer
/// exists: `BadWindow` (3) from the property/tree/attribute/
/// translate requests, and `BadDrawable` (9) from
/// `GetGeometry`, whose argument is a drawable — a window
/// that died after being matched fails its geometry read
/// with 9, not 3, and must still read as disappeared rather
/// than as a geometry failure. No other checked reply
/// request here takes a drawable, so 9 cannot mean anything
/// else in this family.
fn x11_error_is_dead_window(error_code: u8) -> bool {
    matches!(error_code, 3 | 9)
}

/// Checked form of a reply X11 request for window
/// enumeration: `Err(None)` = the window died mid-scan
/// (`BadWindow`/`BadDrawable` — excluding it is correct,
/// the list is not incomplete for it), `Err(Some(detail))`
/// = a genuine failure (bad atom, lost connection) that
/// makes whatever the caller builds from the reply
/// potentially incomplete.
fn x11_reply<T: x11rb::x11_utils::TryParse>(
    cookie: Result<x11rb::cookie::Cookie<'_, RustConnection, T>, x11rb::errors::ConnectionError>,
) -> Result<T, Option<String>> {
    let cookie = cookie.map_err(|e| Some(e.to_string()))?;
    cookie.reply().map_err(|e| match e {
        x11rb::errors::ReplyError::X11Error(err) if x11_error_is_dead_window(err.error_code) => {
            None
        }
        x11rb::errors::ReplyError::X11Error(err) => Some(match err.request_name {
            Some(name) => format!("X11 error code {} from {name}", err.error_code),
            None => format!("X11 error code {}", err.error_code),
        }),
        other => Some(other.to_string()),
    })
}

/// Keep the first failure of a multi-leg window op while still
/// attempting the remaining legs.
fn first_error(result: Result<(), String>, next: Result<(), String>) -> Result<(), String> {
    match result {
        Err(_) => result,
        Ok(()) => next,
    }
}

fn moveresize_data(rect: Rect) -> [u32; 5] {
    let flags = 1 // gravity: NorthWest
        | (1 << 8) // x present
        | (1 << 9) // y present
        | (1 << 10) // width present
        | (1 << 11) // height present
        | (1 << 12); // source: application
    [
        flags,
        // x/y are signed INT32 in the EWMH payload, but the WM
        // forwards them to ConfigureWindow's INT16 fields — clamp
        // like the bare-X path instead of letting the WM truncate
        // (the dialog allows ±100000, well past the INT16 range).
        clamp_x11_coord(rect.left) as u32,
        clamp_x11_coord(rect.top) as u32,
        clamp_x11_size(rect.width()),
        clamp_x11_size(rect.height()),
    ]
}

/// Window origin from a `TranslateCoordinates` reply to this
/// screen's root. `same_screen = false` means the window is
/// on a different X screen and `dst_x`/`dst_y` are not
/// coordinates in this root's space (the server replies
/// 0, 0 in practice) — using them silently anchored the
/// rect at the root's top-left corner. That is a failure
/// the callers warn about, not the dead-window case: the
/// window is alive, its position just cannot be expressed
/// in the coordinate space capture/injection operate on.
fn translated_window_origin(
    same_screen: bool,
    dst_x: i16,
    dst_y: i16,
) -> Result<(i32, i32), String> {
    if same_screen {
        Ok((i32::from(dst_x), i32::from(dst_y)))
    } else {
        Err("the window is on a different X screen, so its position \
             is not in this screen's coordinates"
            .to_string())
    }
}

/// Warning kind/message for a pointer on a different X screen,
/// shared by recording (pending stash — no host reachable on
/// the capture thread) and `get_cursor_pos` (host gate) so the
/// two surfaces dedup against each other instead of warning
/// twice for one episode.
const POINTER_OTHER_SCREEN_KEY: &str = "x11-pointer-other-screen";
const POINTER_OTHER_SCREEN_MSG: &str = "The pointer is on a different X screen, so its \
     position is not in this screen's coordinates — mouse input there will not be \
     recorded and cursor-relative commands cannot use its position";

/// Pointer position from a `QueryPointer` reply against this
/// screen's root. `same_screen = false` means the pointer is
/// on a different X screen and `root_x`/`root_y` are that
/// screen's coordinates, not this root's — reporting them
/// recorded other-screen clicks at bogus positions on this
/// screen and anchored cursor-relative moves there. `None`
/// withholds the position; callers warn once per episode.
fn pointer_position(same_screen: bool, root_x: i16, root_y: i16) -> Option<(i32, i32)> {
    same_screen.then_some((i32::from(root_x), i32::from(root_y)))
}

/// Expand a client rect by `_NET_FRAME_EXTENTS`
/// `[left, right, top, bottom]`. The extents come from a window
/// property any client can set, so they can be up to u32::MAX:
/// saturate instead of wrapping (a plain `as i32` cast turned
/// values past i32::MAX negative and shrank the rect, and the
/// edge arithmetic could overflow).
fn apply_frame_extents(rect: Rect, extents: [u32; 4]) -> Rect {
    // i64 arithmetic: clamping the extent to i32::MAX first would
    // land one short of i32::MIN on the subtract side.
    let sub =
        |edge: i32, v: u32| (edge as i64 - v as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let add =
        |edge: i32, v: u32| (edge as i64 + v as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    Rect::new(
        sub(rect.left, extents[0]),
        sub(rect.top, extents[2]),
        add(rect.right, extents[1]),
        add(rect.bottom, extents[3]),
    )
}

/// Intersect `rect` with the root window `(0, 0, root_w, root_h)`.
/// `None` when the intersection is empty (fully off-screen).
/// Primary-monitor size selection: the RandR primary output's CRTC
/// wins, else the first active CRTC, else the root (single-monitor
/// and RandR-less servers).
fn primary_size_from(
    primary: Option<(i32, i32)>,
    active: &[(i32, i32)],
    root: (i32, i32),
) -> (i32, i32) {
    primary
        .filter(|(w, h)| *w > 0 && *h > 0)
        .or_else(|| active.iter().copied().find(|(w, h)| *w > 0 && *h > 0))
        .unwrap_or(root)
}

/// Primary-monitor origin selection, mirroring [`primary_size_from`]:
/// the RandR primary CRTC's `(x, y)` wins, else the first active
/// CRTC's, else the root origin. Rects are `(x, y, w, h)`.
fn primary_origin_from(
    primary: Option<(i32, i32, i32, i32)>,
    active: &[(i32, i32, i32, i32)],
) -> (i32, i32) {
    primary
        .filter(|&(_, _, w, h)| w > 0 && h > 0)
        .or_else(|| active.iter().copied().find(|&(_, _, w, h)| w > 0 && h > 0))
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((0, 0))
}

/// Union rect of the granted portal streams (logical compositor
/// coords, origin possibly non-zero/negative when the granted
/// monitor sits right of / below / left of the primary). The
/// default `screen_bounds` (`0,0,first-stream-size`) clamped pixel
/// searches away from such a monitor entirely.
fn portal_union_bounds(streams: &[PortalStream]) -> Option<Rect> {
    let mut union: Option<Rect> = None;
    for s in streams
        .iter()
        .filter(|s| s.has_geometry && s.width > 0 && s.height > 0)
    {
        let r = Rect::new(
            s.x,
            s.y,
            s.x.saturating_add(s.width),
            s.y.saturating_add(s.height),
        );
        union = Some(match union {
            None => r,
            Some(u) => Rect::new(
                u.left.min(r.left),
                u.top.min(r.top),
                u.right.max(r.right),
                u.bottom.max(r.bottom),
            ),
        });
    }
    union
}

fn clamp_to_root(rect: Rect, root_w: i32, root_h: i32) -> Option<Rect> {
    let r = Rect::new(
        rect.left.clamp(0, root_w),
        rect.top.clamp(0, root_h),
        rect.right.clamp(0, root_w),
        rect.bottom.clamp(0, root_h),
    );
    (r.width() > 0 && r.height() > 0).then_some(r)
}

/// (red, green, blue) masks for the visual a `GetImage` reply came
/// from. Falls back to the root visual when the reply carries no
/// visual id, then to the de-facto standard 24/32bpp masks; `None`
/// for palette visuals we cannot honestly convert (depth < 15 or
/// zero masks would produce wrong colours, not an error the caller
/// can see).
fn visual_masks(
    screen: &x11rb::protocol::xproto::Screen,
    depth: u8,
    visual: u32,
) -> Option<(u32, u32, u32)> {
    let want = if visual != 0 {
        visual
    } else {
        screen.root_visual
    };
    for d in &screen.allowed_depths {
        if d.depth != depth {
            continue;
        }
        if let Some(v) = d.visuals.iter().find(|v| v.visual_id == want) {
            if v.red_mask != 0 && v.green_mask != 0 && v.blue_mask != 0 {
                return Some((v.red_mask, v.green_mask, v.blue_mask));
            }
            return None;
        }
    }
    (depth >= 24).then_some((0x00ff_0000, 0x0000_ff00, 0x0000_00ff))
}

/// One colour component of `pixel` scaled to 8 bits: extract by
/// mask, then rescale the mask's range onto 0..=255 (identity for
/// the usual 8-bit masks, correct 5/6-bit expansion for depth 16).
fn component8(pixel: u32, mask: u32) -> Option<u8> {
    if mask == 0 {
        return None;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    if max == 0 || (max + 1) & max != 0 {
        return None; // non-contiguous mask: not a TrueColor visual
    }
    let v = (pixel & mask) >> shift;
    Some(((v * 255 + max / 2) / max) as u8)
}

/// Convert an X11 `ZPixmap` payload to packed RGB24 (the engine's
/// `ScreenCaptureRgb24` contract). Handles the formats real servers
/// return for depth 16/24/32 (16/24/32 bits per pixel), both image
/// byte orders, and scanline padding. Anything else is `None`.
fn zpixmap_to_rgb24(
    data: &[u8],
    width: usize,
    height: usize,
    bits_per_pixel: u8,
    scanline_pad_bits: u8,
    lsb_first: bool,
    masks: (u32, u32, u32),
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || !matches!(bits_per_pixel, 16 | 24 | 32) {
        return None;
    }
    let bytes_pp = usize::from(bits_per_pixel) / 8;
    let pad_bits = usize::from(scanline_pad_bits).max(8);
    let stride = (width * usize::from(bits_per_pixel)).div_ceil(pad_bits) * pad_bits / 8;
    // Last row need not carry its padding in the payload.
    if data.len() < stride * (height - 1) + width * bytes_pp {
        return None;
    }
    let mut rgb = Vec::with_capacity(width * height * 3);
    for row in 0..height {
        let row_data = &data[row * stride..row * stride + width * bytes_pp];
        for px in row_data.chunks_exact(bytes_pp) {
            let mut pixel: u32 = 0;
            if lsb_first {
                for (i, b) in px.iter().enumerate() {
                    pixel |= u32::from(*b) << (8 * i);
                }
            } else {
                for b in px {
                    pixel = (pixel << 8) | u32::from(*b);
                }
            }
            rgb.push(component8(pixel, masks.0)?);
            rgb.push(component8(pixel, masks.1)?);
            rgb.push(component8(pixel, masks.2)?);
        }
    }
    Some(rgb)
}

impl Default for LinuxHost {
    fn default() -> Self {
        Self::new()
    }
}

/// What kind of graphical session this process is in, as far as the
/// X11-only Linux backend is concerned. The distinction that matters
/// most is [`LinuxSession::WaylandXWayland`]: `DISPLAY` is set and
/// every X11 call succeeds, yet recording, hotkeys, injection,
/// capture and window ops only ever see XWayland clients — without
/// an explicit diagnostic that partial function reads as random
/// macro failure against native Wayland apps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxSession {
    /// Real X11 session (or X forwarding): full backend.
    X11,
    /// Wayland compositor with XWayland: backend works, but only
    /// against XWayland clients.
    WaylandXWayland,
    /// Wayland compositor without XWayland (`DISPLAY` unset): the
    /// GUI can still run natively, the backend cannot do anything.
    WaylandNative,
    /// No display server at all (cron, CI, ssh without forwarding).
    Headless,
}

/// Classify the session from the three environment variables every
/// Linux desktop sets. Pure so the matrix is unit-testable without
/// mutating process env. An explicit `XDG_SESSION_TYPE` wins over a
/// stray `WAYLAND_DISPLAY` (nested compositors and forwarded
/// sessions leak both ways); otherwise `WAYLAND_DISPLAY` presence
/// decides. Empty/whitespace values count as unset — a blank
/// `DISPLAY` is how broken launchers present, and X11 connect
/// would fail on it anyway.
pub fn classify_linux_session(
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
) -> LinuxSession {
    let present = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
    let wayland = match xdg_session_type
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("wayland") => true,
        Some("x11") => false,
        _ => present(wayland_display),
    };
    match (wayland, present(display)) {
        (false, true) => LinuxSession::X11,
        (true, true) => LinuxSession::WaylandXWayland,
        (true, false) => LinuxSession::WaylandNative,
        (false, false) => LinuxSession::Headless,
    }
}

/// [`classify_linux_session`] over the live process environment.
pub fn linux_session() -> LinuxSession {
    classify_linux_session(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
    )
}

/// The one-time stderr diagnostic for a session, or `None` when the
/// backend is fully functional (real X11). Wording names what does
/// and does not work plus the remedy, instead of the old generic
/// "no X11 DISPLAY" that conflated Wayland-native with headless
/// and said nothing at all under XWayland.
pub fn linux_session_diagnostic(session: LinuxSession) -> Option<&'static str> {
    Some(match session {
        LinuxSession::X11 => return None,
        LinuxSession::WaylandXWayland => {
            "openrecorder: warning: Wayland session with XWayland — the Linux \
             backend is X11-only and reaches XWayland clients only: recording, \
             global hotkeys, input injection/blocking, screen capture, window \
             operations and clipboard do not see native Wayland windows \
             (recording/hotkeys only fire while an XWayland client is focused; \
             capture contains XWayland content only). Use an X11 session for \
             full function; native Wayland needs portal/libei support, which \
             is not implemented (see internal notes B1/BJ1)"
        }
        LinuxSession::WaylandNative => {
            "openrecorder: warning: native Wayland session without XWayland \
             (no X11 DISPLAY) — input injection goes through the \
             xdg-desktop-portal RemoteDesktop interface (consent dialog on \
             first playback, restore token after), global hotkeys \
             through the GlobalShortcuts portal (consent dialog, the \
             desktop may bind different triggers), and recording \
             through the InputCapture portal (consent dialog; capture \
             is barrier-triggered — push the pointer against a screen \
             edge to start, and input is diverted from the desktop \
             while capture is active, so it is not equivalent to X11 \
             recording), and screen capture reads PipeWire frames \
             from the granted monitor stream, and text clipboard \
             goes through the Clipboard portal on that same session \
             (selection lives while the session does), but window \
             operations and dialog modality are unavailable; the GUI \
             itself still runs. Enable XWayland or use an X11 session \
             for full function (see internal notes B1/BJ1)"
        }
        LinuxSession::Headless => {
            "openrecorder: warning: no X11 DISPLAY — Linux input injection, \
             cursor, screen-size, screen-capture, recording, hotkey, window \
             and clipboard commands will be no-ops (headless session; see \
             internal notes BJ1)"
        }
    })
}

/// Suffix for connect-failure warnings when `DISPLAY` was supposed
/// to be XWayland — the usual cause is the compositor's XWayland
/// having exited, which the raw connect error does not suggest.
fn xwayland_hint() -> &'static str {
    if linux_session() == LinuxSession::WaylandXWayland {
        " (DISPLAY points at XWayland, which may have exited)"
    } else {
        ""
    }
}

/// The session diagnostic's own `Once`, shared by host creation
/// (GUI/launcher startup) and the backend-op backstop
/// ([`warn_session_once`]) so whichever raises first wins and
/// the other queues no duplicate. Deliberately separate from
/// the per-kind `warn_backend` gate: a clipboard or connect
/// failure must not suppress the session diagnostic, nor the
/// other way round.
static SESSION_WARN_ONCE: std::sync::Once = std::sync::Once::new();

/// Print [`linux_session_diagnostic`] for the live session, once
/// per process — the backstop for paths that run without (or
/// before) a host: connect paths, the modal-dialog helper, the
/// block-input thread. Host creation normally raises it first.
fn warn_session_once() {
    raise_session_diagnostic(
        linux_session(),
        &SESSION_WARN_ONCE,
        &PENDING_BACKEND_WARNINGS,
    );
}

/// Raise `session`'s diagnostic through `once`: stderr line plus
/// a stash in `pending`, which the next `take_backend_warnings`
/// drain folds into the warn-once GUI queue. Headless runs have
/// no GUI to drain it and keep the stderr line only; a real X11
/// session has no diagnostic and raises nothing.
fn raise_session_diagnostic(
    session: LinuxSession,
    once: &std::sync::Once,
    pending: &Mutex<PendingWarningStash>,
) {
    once.call_once(|| {
        if let Some(msg) = linux_session_diagnostic(session) {
            crate::err_line!("{msg}");
            stash_pending_into(pending, "linux-session", msg);
        }
    });
}

/// Pending backend warnings raised where no `LinuxHost` is
/// reachable, plus the re-arms for kinds that recovered before
/// a drain could apply them. One lock for both halves, so a
/// warn, a re-arm, and a drain linearize against each other
/// (see `LinuxHost::drain_pending_backend_warnings`).
#[derive(Default)]
struct PendingWarningStash {
    /// Stashed warnings, drained into the warn-once GUI queue
    /// by `LinuxHost::take_backend_warnings`; the stderr line
    /// is logged at raise time, so draining must not log again.
    pending: Vec<(String, String)>,
    /// Pending re-arms: the degradation recovered, so the host
    /// gate must forget the kind — at the next drain, or at a
    /// direct claim for the same key before it, whichever
    /// comes first (and any not-yet-drained pending copy is
    /// dropped at re-arm time, so a recurrence after the
    /// recovery stashes afresh instead of deduping against
    /// the pre-recovery copy). Dialog caps are not refunded,
    /// like the gate's own forget.
    forgets: Vec<String>,
}

/// Process-wide [`PendingWarningStash`] (session diagnostic,
/// block-input re-grab on its grab thread, portal threads).
static PENDING_BACKEND_WARNINGS: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash {
    pending: Vec::new(),
    forgets: Vec::new(),
});

/// Most pending warnings stashed across all kinds. The stash is
/// only drained by a GUI host, so a headless run raising one
/// distinct subject after another (a failing path per macro
/// iteration) would otherwise retain every one for the process
/// lifetime — the other backends have no such stash and queue
/// only gate-claimed dialogs. The cap sits comfortably above
/// the gate's total dialog budget, so a burst before a drain
/// still saturates the dialogs and their summary even if some
/// stashed entries dedup at the drain; past it, new warnings
/// are log-only, like the gate's tracking cap.
const MAX_PENDING_BACKEND_WARNINGS: usize = 64;
/// Most pending warnings stashed per kind: the gate's per-kind
/// dialog cap plus one, so the drain can still claim the
/// summary that reports the cap. One kind naming endless
/// subjects must not crowd every other kind out of the stash.
const MAX_PENDING_BACKEND_WARNINGS_PER_KIND: usize = MAX_WARNING_DIALOGS_PER_KIND + 1;
/// Most chars of a pending warning's message retained. The
/// rendered log/dialog line elides to a few hundred chars, so
/// keeping a macro-supplied path or OS error string whole
/// would retain unbounded text per entry. An overlong message
/// folds to a prefix plus the gate's hash pair of the whole
/// message (see [`bounded_pending_warning_message`]) instead
/// of truncating: subjects differing only past the bound stay
/// distinct, as they do on the direct queue path.
const MAX_PENDING_WARNING_CHARS: usize = 1024;
/// Most pending re-arms retained in the stash. Every current
/// caller passes a static kind, so this only bounds a future dynamic key;
/// dropping a re-arm past the cap leaves that kind latched
/// rather than growing the stash.
const MAX_PENDING_WARNING_FORGETS: usize = 64;
/// Most chars of a pending warning's key retained verbatim.
/// Every current caller passes a short static kind and puts
/// the dynamic subject in the message, but the gate's key
/// contract allows a `kind:subject` key (e.g. a pattern), and
/// retaining such a key whole would pin unbounded text per
/// stashed entry and per pending re-arm despite the count
/// caps. An overlong key folds to its kind plus the gate's
/// hash pair of the whole key (see
/// [`bounded_pending_warning_key`]) instead of truncating:
/// two subjects sharing a long prefix must not falsely dedup
/// when their messages also match.
const MAX_PENDING_WARNING_KEY_CHARS: usize = 256;
/// Most chars of a folded key's kind retained verbatim; a
/// longer kind (a key with no `:` is its own kind) folds to
/// its hash pair as well, so same-kind grouping for the
/// per-kind cap and the host gate is preserved either way.
const MAX_PENDING_WARNING_KIND_CHARS: usize = 128;

/// The retained form of a pending-warning key: verbatim at or
/// under [`MAX_PENDING_WARNING_KEY_CHARS`] (every current
/// caller, so drained claims and re-arms keep the exact gate
/// identity a direct queue would claim), otherwise
/// `kind:pending-key-hash-<hash pair of the whole key>`, with
/// an overlong kind itself replaced by its hash pair. The
/// fold is deterministic, so a re-arm naming the raw key
/// matches the stashed copy and the drained gate claim, and
/// distinct overlong keys stay distinct up to the same hash
/// collision the gate's own identity already accepts.
fn bounded_pending_warning_key(key: &str) -> std::borrow::Cow<'_, str> {
    if key.chars().count() <= MAX_PENDING_WARNING_KEY_CHARS {
        return std::borrow::Cow::Borrowed(key);
    }
    let kind = pending_warning_kind(key);
    let kind = if kind.chars().count() <= MAX_PENDING_WARNING_KIND_CHARS {
        kind.to_string()
    } else {
        let (a, b) = warning_identity(kind, "");
        format!("{a:016x}{b:016x}")
    };
    let (a, b) = warning_identity(key, "");
    std::borrow::Cow::Owned(format!("{kind}:pending-key-hash-{a:016x}{b:016x}"))
}

/// The retained form of a pending-warning message: verbatim at
/// or under [`MAX_PENDING_WARNING_CHARS`], otherwise the
/// message with whitespace runs collapsed and the ends trimmed
/// — the gate identity's own normalization, so a whitespace-
/// only rewording folds to the same form the gate would judge
/// it — cut to a prefix plus `…[warning-hash-<hash pair of
/// the whole message>]` when even the collapsed form is
/// overlong. Truncating instead split one warning into two
/// gate identities (the stash retained the first
/// [`MAX_PENDING_WARNING_CHARS`] chars, a direct queue claimed
/// the full message), so the same failure dialoged twice and
/// an exact re-arm naming the full message never cleared the
/// drained claim; the fold keeps distinct subjects distinct
/// up to the same hash collision the gate's own identity
/// already accepts. Deterministic and idempotent (the result
/// is at most the bound, so a drained message re-folds to
/// itself), and only a bounded prefix is ever materialized,
/// however long the input.
fn bounded_pending_warning_message(msg: &str) -> std::borrow::Cow<'_, str> {
    if msg.chars().take(MAX_PENDING_WARNING_CHARS + 1).count() <= MAX_PENDING_WARNING_CHARS {
        return std::borrow::Cow::Borrowed(msg);
    }
    // Collapse whitespace exactly as `warning_identity` does,
    // retaining only the first bound's worth of chars while
    // still counting the collapsed length.
    let mut collapsed = String::new();
    let mut collapsed_chars = 0_usize;
    let mut pending_space = false;
    let mut wrote_any = false;
    let push = |collapsed: &mut String, collapsed_chars: &mut usize, ch: char| {
        *collapsed_chars = collapsed_chars.saturating_add(1);
        if *collapsed_chars <= MAX_PENDING_WARNING_CHARS {
            collapsed.push(ch);
        }
    };
    for ch in msg.chars() {
        if ch.is_whitespace() {
            pending_space = wrote_any;
            continue;
        }
        if pending_space {
            push(&mut collapsed, &mut collapsed_chars, ' ');
            pending_space = false;
        }
        push(&mut collapsed, &mut collapsed_chars, ch);
        wrote_any = true;
    }
    if collapsed_chars <= MAX_PENDING_WARNING_CHARS {
        return std::borrow::Cow::Owned(collapsed);
    }
    let (a, b) = warning_identity("", msg);
    let marker = format!("\u{2026}[warning-hash-{a:016x}{b:016x}]");
    let prefix_chars = MAX_PENDING_WARNING_CHARS - marker.chars().count();
    let mut folded: String = collapsed.chars().take(prefix_chars).collect();
    folded.push_str(&marker);
    std::borrow::Cow::Owned(folded)
}

/// Re-arm a pending-warning kind after its degradation
/// recovered: drop any not-yet-drained pending copy and queue
/// the gate re-arm for the next drain (or a direct claim for
/// the same key before it), atomically under the stash lock
/// so a concurrent drain cannot claim the stale copy or lose
/// a recurrence stashed after the recovery.
pub(super) fn forget_pending_warning_key(key: &str) {
    forget_pending_warning_key_into(&PENDING_BACKEND_WARNINGS, key);
}

fn forget_pending_warning_key_into(slot: &Mutex<PendingWarningStash>, key: &str) {
    // Retain/compare the bounded form the stash stored, so a
    // re-arm naming an overlong raw key still matches it.
    let key = bounded_pending_warning_key(key);
    let mut stash = slot.lock().unwrap_or_else(|e| e.into_inner());
    stash.pending.retain(|(k, _)| k != key.as_ref());
    if stash.forgets.len() < MAX_PENDING_WARNING_FORGETS
        && !stash.forgets.iter().any(|k| k == key.as_ref())
    {
        stash.forgets.push(key.into_owned());
    }
}

/// The kind a pending-warning key counts against for the
/// per-kind stash cap — the host gate's rule: the key up to
/// its first `:` (dynamic subjects follow it), or the whole
/// key when it has none.
fn pending_warning_kind(key: &str) -> &str {
    match key.split(':').next() {
        Some(kind) if !kind.is_empty() => kind,
        _ => key,
    }
}

/// Stash one pending warning, bounded by
/// [`MAX_PENDING_BACKEND_WARNINGS`] /
/// [`MAX_PENDING_BACKEND_WARNINGS_PER_KIND`] /
/// [`MAX_PENDING_WARNING_CHARS`] /
/// [`MAX_PENDING_WARNING_KEY_CHARS`]. Returns whether the caller
/// should log the raise-time stderr line: `true` for a new
/// kind+subject, whether it was stashed or dropped past a cap
/// (log-only, like the host gate's tracking cap — a repeat of
/// a dropped warning logs again, since nothing retained it),
/// and `false` for a repeat of a stashed warning.
fn stash_pending_into(slot: &Mutex<PendingWarningStash>, key: &str, msg: &str) -> bool {
    // Queued dialogs carry the bare message; the raise-time
    // stderr line keeps its prefix.
    let msg = msg.strip_prefix("openrecorder: warning: ").unwrap_or(msg);
    // Retain only the bounded message form (see
    // [`MAX_PENDING_WARNING_CHARS`]); dedup judges that form,
    // so the drain claims the same gate identity a direct
    // queue of the full message would.
    let msg: String = bounded_pending_warning_message(msg).into_owned();
    // Retain only the bounded key form (see
    // [`MAX_PENDING_WARNING_KEY_CHARS`]); dedup and the
    // per-kind count judge that form, whose kind the fold
    // preserves.
    let key = bounded_pending_warning_key(key);
    let mut stash = slot.lock().unwrap_or_else(|e| e.into_inner());
    let pending = &mut stash.pending;
    // Dedup by kind+subject like the host gate: the same kind
    // naming a different subject is a different warning.
    if pending.iter().any(|(k, m)| k == key.as_ref() && m == &msg) {
        return false;
    }
    let kind = pending_warning_kind(&key);
    let same_kind = pending
        .iter()
        .filter(|(k, _)| pending_warning_kind(k) == kind)
        .count();
    if pending.len() < MAX_PENDING_BACKEND_WARNINGS
        && same_kind < MAX_PENDING_BACKEND_WARNINGS_PER_KIND
    {
        pending.push((key.into_owned(), msg));
    }
    true
}

/// Warn about a degradation raised where no `LinuxHost` is
/// reachable (portal manager/grab threads): stderr line plus a
/// pending stash the next `take_backend_warnings` drain folds
/// into the warn-once GUI queue, once per kind+subject while
/// pending — the host gate keeps the GUI dialog warn-once after
/// the drain, and headless runs keep the stderr line only. Each
/// kind gets its own key so one failure cannot swallow another
/// for the whole process. Past the stash caps a new warning is
/// log-only (see [`stash_pending_into`]).
pub(super) fn warn_pending_once(key: &str, msg: &str) {
    warn_pending_once_into(&PENDING_BACKEND_WARNINGS, key, msg);
}

/// [`warn_pending_once`] over an explicit slot, for tests.
/// Returns whether this call claimed the kind+subject (and so
/// logged, including log-only past the stash caps); a repeat
/// while still pending stays silent.
fn warn_pending_once_into(slot: &Mutex<PendingWarningStash>, key: &str, msg: &str) -> bool {
    if stash_pending_into(slot, key, msg) {
        // The stash keeps the raw message for dedup/gate
        // identity; only the rendered log line is bounded.
        crate::err_line!("{}", bounded_warning_line(msg));
        true
    } else {
        false
    }
}

/// `_NET_WM_STATE` list with `modal` appended iff absent — the
/// property merge [`linux_x11_set_modal_dialog`] applies so a state
/// the WM already recorded (maximized, above, …) is never clobbered.
fn merge_modal_state(existing: &[u32], modal: u32) -> Vec<u32> {
    let mut states = existing.to_vec();
    if !states.contains(&modal) {
        states.push(modal);
    }
    states
}

/// Make `dialog` a modal transient of `owner` on X11 — the Linux
/// equivalent of the desktop UI `ShowDialog(owner)` disabling the owner
/// (UI-1): `WM_TRANSIENT_FOR` (ICCCM) ties the dialog to its owner
/// and `_NET_WM_STATE_MODAL` (EWMH) tells the WM to keep it above
/// the owner and refuse owner activation while it is up, the same
/// pairing Gtk/Qt set for modal dialogs. Both the property (read by
/// the WM at map time) and the `_NET_WM_STATE` client message
/// (honoured for an already-mapped window) are sent, since the
/// Slint dialog is shown before its native handle can be resolved.
/// Returns `false` — leaving the dialog modeless, the previous
/// behaviour — when there is no usable X11 display (Wayland-native
/// has no client-driven modal primitive; XWayland windows do get
/// this) or the ids are degenerate. Best-effort by design: a WM
/// that ignores modal state degrades to the old modeless dialog,
/// never to a broken one. No undo is needed: the properties die
/// with the dialog window, and re-showing re-applies them.
pub fn linux_x11_set_modal_dialog(dialog: u32, owner: u32) -> bool {
    use x11rb::protocol::xproto::PropMode;
    if dialog == 0 || owner == 0 || dialog == owner {
        return false;
    }
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        // Wayland-native/headless: no modal primitive, but say why
        // once instead of silently leaving every dialog modeless.
        warn_session_once();
        return false;
    }
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return false;
    };
    let root = conn.setup().roots[screen_num].root;
    let atom = |name: &str| -> Option<u32> {
        conn.intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    let (Some(net_wm_state), Some(net_wm_state_modal)) =
        (atom("_NET_WM_STATE"), atom("_NET_WM_STATE_MODAL"))
    else {
        return false;
    };
    // ICCCM transient-for: owner id as a single WINDOW value.
    let transient_ok = conn
        .change_property(
            PropMode::REPLACE,
            dialog,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            32,
            1,
            &owner.to_ne_bytes(),
        )
        .is_ok();
    // EWMH modal state, merged into whatever the WM already set.
    let existing: Vec<u32> = conn
        .get_property(false, dialog, net_wm_state, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .map(|r| {
            r.value
                .chunks_exact(4)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect()
        })
        .unwrap_or_default();
    let states = merge_modal_state(&existing, net_wm_state_modal);
    let bytes: Vec<u8> = states.iter().flat_map(|v| v.to_ne_bytes()).collect();
    let state_ok = conn
        .change_property(
            PropMode::REPLACE,
            dialog,
            net_wm_state,
            AtomEnum::ATOM,
            32,
            states.len() as u32,
            &bytes,
        )
        .is_ok();
    // Raise above the owner as well: with no WM (bare X/Xvfb) the
    // transient/modal properties alone never restack, and the
    // startup TrialForm gate maps before `window.run()` maps the
    // main window over it, leaving the gate invisible behind
    // MainForm (UI-2 finding, 2026-12-13). With a WM this is the
    // same stacking the modal state already requests.
    let _ = conn.configure_window(
        dialog,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    );
    // Already-mapped windows: ask the WM to add the state now.
    let event = ClientMessageEvent {
        response_type: 33, // ClientMessage
        format: 32,
        sequence: 0,
        window: dialog,
        type_: net_wm_state,
        data: net_wm_state_data(1, net_wm_state_modal, 0).into(),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    );
    // Round-trip so the properties are on the server before the
    // caller proceeds (and so a dead display reports failure).
    let synced = conn
        .get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    transient_ok && state_ok && synced
}

/// Parse an EWMH `_NET_WORKAREA` property value (format 32): four
/// CARDINALs per desktop (`x, y, width, height`); the first desktop's
/// rect is the primary working area. `None` for a short value or a
/// degenerate (zero-area) rect, so the caller can fall back to the
/// full root geometry.
fn parse_net_workarea(value: &[u8]) -> Option<(i32, i32, i32, i32)> {
    let mut words = value
        .chunks_exact(4)
        .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as i32);
    let rect = (words.next()?, words.next()?, words.next()?, words.next()?);
    (rect.2 > 0 && rect.3 > 0).then_some(rect)
}

/// Primary working area on X11 — `(left, top, width, height)` in
/// physical pixels, top-left origin: the EWMH `_NET_WORKAREA` the WM
/// publishes (excludes panels/docks, like `SPI_GETWORKAREA`), falling
/// back to the full root-window geometry when no WM publishes one
/// (bare X / Xvfb). `None` when there is no usable X11 display
/// (Wayland-native/headless), leaving callers on their previous
/// fallback. Without this, `CenterScreen` dialogs (the startup
/// TrialForm gate, Register, About) had no working area on Linux and
/// stayed at the default (0, 0) position, partly covered by the main
/// window (UI-2 screenshot finding, 2026-12-13).
pub fn linux_x11_primary_working_area() -> Option<(i32, i32, i32, i32)> {
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        return None;
    }
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen_num].root;
    if let Ok(cookie) = conn.intern_atom(false, b"_NET_WORKAREA") {
        if let Ok(reply) = cookie.reply() {
            if let Ok(cookie) =
                conn.get_property(false, root, reply.atom, AtomEnum::CARDINAL, 0, 16)
            {
                if let Ok(prop) = cookie.reply() {
                    if prop.format == 32 {
                        if let Some(rect) = parse_net_workarea(&prop.value) {
                            return Some(rect);
                        }
                    }
                }
            }
        }
    }
    let geom = conn.get_geometry(root).ok()?.reply().ok()?;
    (geom.width > 0 && geom.height > 0).then_some((
        i32::from(geom.x),
        i32::from(geom.y),
        i32::from(geom.width),
        i32::from(geom.height),
    ))
}

/// Same error contract as [`connect_x11`].
fn connect_enigo() -> Result<Enigo, Option<String>> {
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        warn_session_once();
        return Err(None);
    }
    match Enigo::new(&Settings::default()) {
        Ok(e) => {
            warn_session_once();
            Ok(e)
        }
        Err(e) => Err(Some(format!(
            "cannot connect to X11 display ({e:?}){} — \
             Linux input injection, cursor and screen-size commands will be no-ops",
            xwayland_hint()
        ))),
    }
}

/// Whole enigo scroll clicks contained in `residual + delta`
/// (WHEEL_DELTA units, 120 per notch) plus the new remainder.
/// Sign conversion is the caller's job.
///
/// Clicks are capped at ±[`MAX_WHEEL_CLICKS`]: X11 has no wheel-delta
/// channel, so enigo emits one button press/release pair per notch —
/// a hand-edited `WheelDelta` near i32::MAX would otherwise wedge the
/// playback thread (uninterruptibly, inside one command) emitting
/// ~17M synthetic clicks. The cap matches the EditMouseForm field
/// range (±1000 notches); recorded events are a few notches at most.
const MAX_WHEEL_CLICKS: i32 = 1_000;

/// Whether an X11 pointer mapping is the left-handed swap: physical
/// button 1 delivers logical 3 and physical 3 delivers logical 1
/// (what GNOME/KDE "left-handed" sets via `XSetPointerMapping`).
/// Anything else — identity, wheel-only remaps, exotic layouts —
/// is not the swap the command/recording layer compensates for.
fn pointer_mapping_swapped(map: &[u8]) -> bool {
    map.len() >= 3 && map[0] == 3 && map[2] == 1
}

fn wheel_clicks(residual: i32, delta: i32) -> (i32, i32) {
    let total = residual.saturating_add(delta);
    (
        (total / 120).clamp(-MAX_WHEEL_CLICKS, MAX_WHEEL_CLICKS),
        total % 120,
    )
}

/// Windows VK code -> enigo key. Letters/digits go through
/// `Key::Unicode` (layout-aware keysym lookup in enigo's X11
/// transport); named keys use enigo's variants; OEM punctuation VKs
/// (US-layout positions, as in the specified specified) map to their US
/// characters. `None` = no Linux equivalent (synthetic codes such as
/// VK_PROCESSKEY and other Windows-only codes) — the caller no-ops,
/// matching the macOS backend's unmapped-VK behaviour. IME mode VKs
/// map to the X11 Hangul/Henkan keysyms (keysymdef.h), kept in sync
/// with [`vk_to_keysym`]/[`keysym_to_vk`].
fn vk_to_key(vk: i32) -> Option<Key> {
    Some(match vk {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0C => Key::Clear, // VK_CLEAR (numpad 5 with NumLock off)
        0x0D => Key::Return,
        0x10 => Key::Shift,
        0x11 => Key::Control,
        0x12 => Key::Alt,
        0x13 => Key::Pause,
        0x14 => Key::CapsLock,
        0x15 => Key::Other(0xFF31), // VK_KANA/VK_HANGUL -> Hangul toggle
        0x17 => Key::Other(0xFF38), // VK_JUNJA -> Hangul_Jeonja
        0x18 => Key::Other(0xFF33), // VK_FINAL -> Hangul_End
        0x19 => Key::Other(0xFF34), // VK_HANJA/VK_KANJI -> Hangul_Hanja
        0x1C => Key::Other(0xFF23), // VK_IME_CONVERT -> Henkan_Mode
        0x1D => Key::Other(0xFF22), // VK_IME_NONCONVERT -> Muhenkan
        0x1E => Key::Other(0xFF21), // VK_IME_ACCEPT -> Kanji
        0x1F => Key::Other(0xFF2A), // VK_IME_MODECHANGE -> Zenkaku_Hankaku
        0x1B => Key::Escape,
        0x20 => Key::Space,
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::LeftArrow,
        0x26 => Key::UpArrow,
        0x27 => Key::RightArrow,
        0x28 => Key::DownArrow,
        0x29 => Key::Other(0xFF60), // VK_SELECT -> Select keysym
        0x2A => Key::PrintScr,      // VK_PRINT (same keysym as Snapshot)
        0x2B => Key::Other(0xFF62), // VK_EXECUTE -> Execute keysym
        0x2C => Key::PrintScr,      // VK_SNAPSHOT
        0x2F => Key::Other(0xFF6A), // VK_HELP -> Help keysym
        0x2D => Key::Insert,
        0x2E => Key::Delete,
        0x30..=0x39 => Key::Unicode(char::from_digit((vk - 0x30) as u32, 10)?),
        0x41..=0x5A => Key::Unicode((b'a' + (vk - 0x41) as u8) as char),
        0x5B => Key::Meta,          // VK_LWIN -> Super
        0x5C => Key::Other(0xFFEC), // VK_RWIN -> Super_R keysym (no enigo variant on X11)
        0x5D => Key::Other(0xFF67), // VK_APPS -> Menu keysym
        0x60..=0x69 => match vk - 0x60 {
            0 => Key::Numpad0,
            1 => Key::Numpad1,
            2 => Key::Numpad2,
            3 => Key::Numpad3,
            4 => Key::Numpad4,
            5 => Key::Numpad5,
            6 => Key::Numpad6,
            7 => Key::Numpad7,
            8 => Key::Numpad8,
            _ => Key::Numpad9,
        },
        0x6A => Key::Multiply,
        0x6B => Key::Add,
        // VK_SEPARATOR is the numpad comma key, not the main
        // keyboard's comma: inject KP_Separator (enigo has no
        // Separator variant on Linux), matching `vk_to_keysym`.
        0x6C => Key::Other(0xFFAC),
        0x6D => Key::Subtract,
        0x6E => Key::Decimal,
        0x6F => Key::Divide,
        0x70..=0x87 => match vk - 0x70 {
            0 => Key::F1,
            1 => Key::F2,
            2 => Key::F3,
            3 => Key::F4,
            4 => Key::F5,
            5 => Key::F6,
            6 => Key::F7,
            7 => Key::F8,
            8 => Key::F9,
            9 => Key::F10,
            10 => Key::F11,
            11 => Key::F12,
            12 => Key::F13,
            13 => Key::F14,
            14 => Key::F15,
            15 => Key::F16,
            16 => Key::F17,
            17 => Key::F18,
            18 => Key::F19,
            19 => Key::F20,
            20 => Key::F21,
            21 => Key::F22,
            22 => Key::F23,
            _ => Key::F24,
        },
        0x90 => Key::Numlock,
        0x91 => Key::ScrollLock,
        0xA0 => Key::LShift,
        0xA1 => Key::RShift,
        0xA2 => Key::LControl,
        0xA3 => Key::RControl,
        // enigo's LMenu is the Menu keysym on X11, NOT Alt_L —
        // VK_LMENU must inject Alt_L (0xFFE9) or Alt chords break.
        0xA4 => Key::Other(0xFFE9),
        0xA5 => Key::Other(0xFFEA), // VK_RMENU -> Alt_R keysym (RMenu is Windows-only in enigo)
        // Browser/launch keys: enigo's variants are Windows-only, so
        // inject the XF86 keysyms directly (same values as
        // `vk_to_keysym` — keep the pair in sync).
        0xA6 => Key::Other(0x1008FF26), // BrowserBack -> XF86Back
        0xA7 => Key::Other(0x1008FF27), // BrowserForward -> XF86Forward
        0xA8 => Key::Other(0x1008FF29), // BrowserRefresh -> XF86Refresh
        0xA9 => Key::Other(0x1008FF28), // BrowserStop -> XF86Stop
        0xAA => Key::Other(0x1008FF1B), // BrowserSearch -> XF86Search
        0xAB => Key::Other(0x1008FF30), // BrowserFavorites -> XF86Favorites
        0xAC => Key::Other(0x1008FF18), // BrowserHome -> XF86HomePage
        0xAD => Key::VolumeMute,
        0xAE => Key::VolumeDown,
        0xAF => Key::VolumeUp,
        0xB0 => Key::MediaNextTrack,
        0xB1 => Key::MediaPrevTrack,
        0xB2 => Key::MediaStop,
        0xB3 => Key::MediaPlayPause,
        0xB4 => Key::Other(0x1008FF19), // LaunchMail -> XF86Mail
        0xB5 => Key::Other(0x1008FF32), // SelectMedia -> XF86AudioMedia
        0xB6 => Key::Other(0x1008FF33), // LaunchApplication1 -> XF86MyComputer
        0xB7 => Key::Other(0x1008FF1D), // LaunchApplication2 -> XF86Calculator
        // OEM punctuation (US layout positions).
        0xBA => Key::Unicode(';'),
        0xBB => Key::Unicode('='),
        0xBC => Key::Unicode(','),
        0xBD => Key::Unicode('-'),
        0xBE => Key::Unicode('.'),
        0xBF => Key::Unicode('/'),
        0xC0 => Key::Unicode('`'),
        0xDB => Key::Unicode('['),
        0xDC => Key::Unicode('\\'),
        0xDD => Key::Unicode(']'),
        0xDE => Key::Unicode('\''),
        0xE2 => Key::Other(0x3C), // VK_OEM_102 -> less keysym
        _ => return None,
    })
}

/// `ShutdownSystem` codes (1=shutdown 2=reboot 0=logout) -> argv.
/// systemd is the near-universal init on desktop Linux; logout goes
/// through loginctl. Pure so the mapping is unit-testable — actually
/// running these in a test would be a very bad day.
fn shutdown_argv(code: i32) -> Option<&'static [&'static str]> {
    match code {
        1 => Some(&["systemctl", "poweroff"]),
        2 => Some(&["systemctl", "reboot"]),
        0 => Some(&["loginctl", "terminate-session", "self"]),
        _ => None,
    }
}

/// Warning text for a refused shutdown/restart/logoff. Playback
/// carries on after the failure, so this message — queued once
/// for the GUI, since stderr is invisible there — is the only
/// trace that the machine is NOT shutting down; it must name
/// which action was refused. Codes match [`shutdown_argv`].
fn shutdown_failure_warning(code: i32, error: &str) -> String {
    let action = match code {
        0 => "log off",
        2 => "restart",
        _ => "shut down",
    };
    format!("could not {action}: {error} — playback continues")
}

/// Warning text for a refused `loginctl lock-session`.
fn lock_failure_warning(error: &str) -> String {
    format!(
        "could not lock the workstation: {error} — the workstation \
         is NOT locked; playback continues"
    )
}

/// Playback-error text for a failed DIAL-UP/VPN activation:
/// name the connection before the helper detail, like the
/// Windows dial arm names its entry.
fn vpn_connect_failure(name: &str, error: &str) -> String {
    format!("could not connect to {name:?}: {error}")
}

/// XFixes cursor names that mean the hourglass (see
/// `LinuxHost::is_wait_cursor`). Pure for unit tests.
fn is_wait_cursor_name(name: &[u8]) -> bool {
    matches!(name, b"watch" | b"wait")
}

/// Run a system command (`systemctl`/`loginctl`/`nmcli`) to
/// completion, bounded by `timeout`, and report failure honestly:
/// a spawn error, a nonzero exit (with the tool's own first stderr
/// line), or a timeout are all `Err`. The old fire-and-forget spawn
/// discarded the exit status, so a refused shutdown/lock or a
/// failed VPN activation looked exactly like success to the macro.
#[cfg(test)]
fn run_system_command(argv: &[&str], timeout: std::time::Duration) -> Result<(), String> {
    match run_system_command_stoppable(argv, timeout, &|| false) {
        SystemCommandOutcome::Done(result) => result,
        // The stop flag above never fires.
        SystemCommandOutcome::Stopped => Ok(()),
    }
}

/// Outcome of [`run_system_command_stoppable`]: the tool ran to a
/// verdict, or playback stopped and the wait was abandoned.
#[derive(Debug, PartialEq, Eq)]
enum SystemCommandOutcome {
    Done(Result<(), String>),
    Stopped,
}

/// Most of a system tool's first non-empty stderr line
/// [`run_system_command_stoppable`] retains for its error
/// message. A real failure line is a sentence; the cap only
/// bites a misbehaving or wrapper tool spewing one huge
/// newline-free line, which must not grow the retained buffer
/// without bound for the whole wait and then hand the playback
/// error / GUI warning a multi-megabyte detail string.
const SYSTEM_COMMAND_STDERR_LINE_MAX_RETAINED_BYTES: usize = 8 * 1024;

/// [`run_system_command`] polling the playback stop flag: these
/// waits run 10-65 s (lock, shutdown, VPN activation), and a stop
/// used to be invisible until the tool finished — the strip sat
/// in "playing" and the abort took effect up to a minute late. A
/// stop already set at entry spawns nothing. A stop mid-wait
/// abandons the wait and detaches a reaper: the helper is NOT
/// killed, because the request it carries (poweroff, lock, VPN
/// activation) was already issued to the system and killing the
/// client would not retract it — the same outcome as the launcher
/// waits. Callers treat `Stopped` as silent success: no warning
/// or playback error for an abort the user asked for.
fn run_system_command_stoppable(
    argv: &[&str],
    timeout: std::time::Duration,
    is_stopped: &dyn Fn() -> bool,
) -> SystemCommandOutcome {
    if is_stopped() {
        return SystemCommandOutcome::Stopped;
    }
    let Some((prog, args)) = argv.split_first() else {
        return SystemCommandOutcome::Done(Ok(()));
    };
    let child = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        // Stdout is never read — piping it without draining
        // deadlocks a verbose tool on the ~64 KiB pipe buffer
        // until the timeout kills it. Stderr is drained by a
        // thread for the same reason; only its first non-empty
        // line is kept for the error message.
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            return SystemCommandOutcome::Done(Err(format!("failed to run {prog}: {e}")));
        }
    };
    // The drain thread sends the first non-empty line as soon as
    // it sees it, then keeps draining. Returning it via `join`
    // instead would wait for pipe EOF — which a grandchild that
    // inherited stderr (a polkit/secret agent the tool spawned)
    // can delay arbitrarily after the tool itself has exited,
    // hanging playback well past `timeout` on a failure path.
    let stderr_first_line = child.stderr.take().map(|mut stderr| {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::Read as _;
            // Chunked, not `BufRead::lines`: a line is retained
            // only up to
            // [`SYSTEM_COMMAND_STDERR_LINE_MAX_RETAINED_BYTES`]
            // while draining continues past it, so a spewing
            // tool never blocks on a full pipe and never grows
            // this buffer without bound. Bytes are decoded
            // lossily — a non-UTF-8 failure line still yields a
            // detail instead of ending the drain (and with it
            // the pipe) the way `lines` did on its error.
            let mut sent = false;
            let mut line: Vec<u8> = Vec::new();
            // Send the retained line if it has non-whitespace
            // content; returns whether the detail went out. An
            // all-whitespace buffer is dropped and collection
            // continues (next line, or the rest of this one
            // past a capped whitespace run).
            let offer = |line: &mut Vec<u8>| -> bool {
                let text = String::from_utf8_lossy(line);
                let detail = text.trim();
                let has_detail = !detail.is_empty();
                if has_detail {
                    let _ = tx.send(detail.to_string());
                }
                line.clear();
                has_detail
            };
            let mut chunk = [0u8; 8192];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sent {
                            continue;
                        }
                        for &byte in &chunk[..n] {
                            if byte == b'\n' {
                                if offer(&mut line) {
                                    sent = true;
                                    break;
                                }
                            } else if line.len() < SYSTEM_COMMAND_STDERR_LINE_MAX_RETAINED_BYTES {
                                line.push(byte);
                            } else if offer(&mut line) {
                                // The cap is full of real
                                // content: the retained prefix
                                // is the detail, sent now
                                // instead of waiting for a
                                // newline a spewing tool (or a
                                // grandchild holding stderr)
                                // may never send.
                                sent = true;
                                break;
                            } else if !byte.is_ascii_whitespace() {
                                // The capped buffer was all
                                // whitespace (leading padding):
                                // start retaining again from
                                // this byte so the real detail
                                // after it is not lost.
                                line.push(byte);
                            }
                        }
                    }
                }
            }
            if !sent {
                offer(&mut line);
            }
        });
        rx
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return SystemCommandOutcome::Done(Ok(()));
                }
                // Bounded grace for a first line still in flight;
                // a closed pipe disconnects immediately, and a
                // grandchild holding stderr open must not stall
                // the error report (see the drain thread above).
                let detail = stderr_first_line
                    .and_then(|rx| rx.recv_timeout(std::time::Duration::from_millis(500)).ok())
                    .unwrap_or_default();
                return SystemCommandOutcome::Done(Err(if detail.is_empty() {
                    format!("{prog} exited with {status}")
                } else {
                    format!("{prog} exited with {status}: {detail}")
                }));
            }
            Ok(None) if is_stopped() => {
                // Abandon the wait, reap in the background; the
                // helper itself is left alone (see the fn doc).
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return SystemCommandOutcome::Stopped;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return SystemCommandOutcome::Done(Err(format!(
                    "{prog} did not finish within {timeout:?}"
                )));
            }
            Err(e) => {
                return SystemCommandOutcome::Done(Err(format!("failed to run {prog}: {e}")));
            }
        }
    }
}

/// Outcome of [`run_system_command_capture_stoppable`]: the tool
/// ran to a verdict, or playback stopped and the probe was
/// abandoned.
#[derive(Debug, PartialEq, Eq)]
enum SystemCommandCaptureOutcome {
    Done(Result<String, String>),
    Stopped,
}

/// Most probe output [`run_system_command_capture_stoppable`]
/// retains. A real active-connection list is a few KiB
/// (thousands of connections stay well under this); the cap
/// only bites a misbehaving or wrapper tool spewing stdout,
/// which must not grow the retained buffer without bound and
/// OOM the app mid-playback.
const SYSTEM_COMMAND_CAPTURE_MAX_RETAINED_BYTES: usize = 256 * 1024;

/// Like [`run_system_command_stoppable`], but returns the tool's
/// stdout. Stdout is drained on a thread from spawn (a listing
/// larger than the ~64 KiB pipe buffer must not deadlock the tool
/// until the timeout), retaining at most
/// [`SYSTEM_COMMAND_CAPTURE_MAX_RETAINED_BYTES`] and discarding
/// past the cap, and collecting it after exit is bounded by
/// a grace period so a grandchild holding the pipe open cannot
/// hang the caller past the tool's own exit.
///
/// This is for read-only queries (the `nmcli connection show
/// --active` already-active probe): unlike the action-issuing
/// waits in [`run_system_command_stoppable`], nothing has been
/// requested from the system, so a stop mid-wait kills and reaps
/// the helper instead of detaching it — abandoning it would leave
/// a hung query process behind for no benefit. A stop already set
/// at entry spawns nothing. Without a stop the timeout, exit and
/// stdout semantics are exactly the plain capture's.
fn run_system_command_capture_stoppable(
    argv: &[&str],
    timeout: std::time::Duration,
    is_stopped: &dyn Fn() -> bool,
) -> SystemCommandCaptureOutcome {
    if is_stopped() {
        return SystemCommandCaptureOutcome::Stopped;
    }
    let Some((prog, args)) = argv.split_first() else {
        return SystemCommandCaptureOutcome::Done(Ok(String::new()));
    };
    let mut child = match std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            return SystemCommandCaptureOutcome::Done(Err(format!("failed to run {prog}: {e}")));
        }
    };
    let stdout_rx = child.stdout.take().map(|mut stdout| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // Retain only up to the cap, but keep
                        // draining and discarding past it so a
                        // spewing tool never blocks on a full
                        // pipe (and a grandchild that inherited
                        // stdout cannot grow this buffer forever
                        // after the tool itself has exited).
                        let room =
                            SYSTEM_COMMAND_CAPTURE_MAX_RETAINED_BYTES.saturating_sub(buf.len());
                        if n > room {
                            truncated = true;
                        }
                        buf.extend_from_slice(&chunk[..room.min(n)]);
                    }
                }
            }
            if truncated {
                // The cap cut the listing mid-line (possibly
                // mid-UTF-8): drop the incomplete final line
                // rather than let the parser read a truncated
                // name/UUID as a real connection.
                match buf.iter().rposition(|&b| b == b'\n') {
                    Some(last_newline) => buf.truncate(last_newline + 1),
                    None => buf.clear(),
                }
            }
            let _ = tx.send(buf);
        });
        rx
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                // Bounded grace for output still in flight (see
                // the fn doc), polling stop so even that grace
                // does not delay an abort: the tool has exited,
                // there is nothing left to kill or to act on.
                let grace_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(500);
                let buf = loop {
                    let Some(rx) = &stdout_rx else {
                        break Vec::new();
                    };
                    match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                        Ok(buf) => break buf,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            break Vec::new();
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if is_stopped() {
                                return SystemCommandCaptureOutcome::Stopped;
                            }
                            if std::time::Instant::now() >= grace_deadline {
                                break Vec::new();
                            }
                        }
                    }
                };
                return SystemCommandCaptureOutcome::Done(Ok(
                    String::from_utf8_lossy(&buf).into_owned()
                ));
            }
            Ok(Some(status)) => {
                return SystemCommandCaptureOutcome::Done(Err(format!(
                    "{prog} exited with {status}"
                )));
            }
            Ok(None) if is_stopped() => {
                // Read-only probe: kill and reap rather than
                // detach (see the fn doc). Killing also closes
                // stdout, so the drain thread ends.
                let _ = child.kill();
                let _ = child.wait();
                return SystemCommandCaptureOutcome::Stopped;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return SystemCommandCaptureOutcome::Done(Err(format!(
                    "{prog} did not finish within {timeout:?}"
                )));
            }
            Err(e) => {
                return SystemCommandCaptureOutcome::Done(Err(format!(
                    "failed to run {prog}: {e}"
                )));
            }
        }
    }
}

/// Is `name` already an active connection, per the read-only
/// `nmcli connection show --active` probe (`argv`/`timeout` are
/// parameters so tests can substitute a fake helper)? `None`
/// means playback stopped during the probe: the caller must
/// abandon the command silently rather than act on a verdict
/// that never arrived. A failed/timed-out probe reads as
/// not-active, as before.
fn nmcli_already_active_stoppable(
    argv: &[&str],
    timeout: std::time::Duration,
    name: &str,
    is_stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    match run_system_command_capture_stoppable(argv, timeout, is_stopped) {
        SystemCommandCaptureOutcome::Stopped => None,
        SystemCommandCaptureOutcome::Done(result) => Some(
            result
                .map(|out| nmcli_active_connections_contain(&out, name))
                .unwrap_or(false),
        ),
    }
}

/// Does `nmcli -t -f NAME,UUID connection show --active` output list
/// `target` (by connection name or UUID — `connection up id` accepts
/// both)? Terse mode backslash-escapes `:` and `\` inside values;
/// the UUID field never contains either, so the last `:` is the
/// separator. Exact match only: a merely similar active name must
/// not mask a failed activation.
fn nmcli_active_connections_contain(stdout: &str, target: &str) -> bool {
    stdout.lines().any(|line| {
        let Some((name, uuid)) = line.rsplit_once(':') else {
            return false;
        };
        if uuid.trim() == target {
            return true;
        }
        let mut unescaped = String::with_capacity(name.len());
        let mut chars = name.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    unescaped.push(next);
                }
            } else {
                unescaped.push(c);
            }
        }
        unescaped == target
    })
}

// ---- global input capture (XInput2 raw events) + hotkeys (XGrabKey) ----
//
// Recording / `watch_any_input` use XInput2 RAW events selected on the
// root window: raw events are reported for every device regardless of
// focus or grabs, which is the X11 equivalent of the Windows
// WH_KEYBOARD_LL/WH_MOUSE_LL hooks and the macOS CGEventTap. (Plain
// core/XI events selected on root would lose key events to whichever
// window has focus and selects them itself.) Raw events carry no
// root coordinates or modifier state, so button/motion positions come
// from a `QueryPointer` round-trip per event, and key identity from
// the keyboard mapping (first/unshifted keysym -> VK, like the
// Windows hook reporting the base VK regardless of Shift).
//
// Hotkeys use passive `XGrabKey` grabs on root — the X11 equivalent
// of `RegisterHotKey`: the chord is delivered to us instead of the
// focused app, and a chord another client already grabbed fails with
// BadAccess so registration can honestly return `false`.
//
// Known limits, documented in internal notes BJ1: XWayland only on a
// Wayland session; raw events cannot distinguish XTEST-injected input
// from physical input (no injected flag in XI2), so recording sees
// our own injected events too — playback does not run while
// recording, and the record strip's own clicks are trimmed by the
// shared `Recorder` exactly like on Windows.

/// One captured global-input event, the Linux counterpart of the
/// macOS `RecordedInputEvent` stream. `vk` is a Windows VK code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxRecordedEvent {
    Key {
        vk: i32,
        down: bool,
    },
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseButton {
        code: MouseEventCodes,
        x: i32,
        y: i32,
    },
    /// Wheel notch(es): `delta` in WHEEL_DELTA units (+120 = up /
    /// right), at the cursor position when the button event arrived.
    Scroll {
        delta: i32,
        horizontal: bool,
        x: i32,
        y: i32,
    },
}

/// X11 keysym -> Windows VK code (inverse of [`vk_to_key`]'s layout
/// choices). Only the unshifted keysym of a keycode is ever passed
/// here, so shifted punctuation (`!`, `?`, ...) deliberately has no
/// entry — the base key's VK is what Windows records.
fn keysym_to_vk(ks: u32) -> Option<i32> {
    Some(match ks {
        0x61..=0x7A => 0x41 + (ks - 0x61) as i32,       // a-z
        0x41..=0x5A => 0x41 + (ks - 0x41) as i32,       // A-Z (caps-first layouts)
        0x30..=0x39 => ks as i32,                       // 0-9 == VK_0..VK_9
        0x20 => 0x20,                                   // space
        0x3B => 0xBA,                                   // ;
        0x3D => 0xBB,                                   // =
        0x2C => 0xBC,                                   // ,
        0x2D => 0xBD,                                   // -
        0x2E => 0xBE,                                   // .
        0x2F => 0xBF,                                   // /
        0x60 => 0xC0,                                   // `
        0x5B => 0xDB,                                   // [
        0x5C => 0xDC,                                   // backslash
        0x5D => 0xDD,                                   // ]
        0x27 => 0xDE,                                   // '
        0xFF08 => 0x08,                                 // BackSpace
        0xFF09 => 0x09,                                 // Tab
        0xFF0D | 0xFF8D => 0x0D,                        // Return / KP_Enter
        0xFF1B => 0x1B,                                 // Escape
        0xFFFF => 0x2E,                                 // Delete
        0xFF63 => 0x2D,                                 // Insert
        0xFF50 => 0x24,                                 // Home
        0xFF57 => 0x23,                                 // End
        0xFF55 => 0x21,                                 // Prior (PageUp)
        0xFF56 => 0x22,                                 // Next (PageDown)
        0xFF51 => 0x25,                                 // Left
        0xFF52 => 0x26,                                 // Up
        0xFF53 => 0x27,                                 // Right
        0xFF54 => 0x28,                                 // Down
        0xFF60 => 0x29,                                 // Select
        0xFF61 => 0x2C,                                 // Print (canonical: Snapshot)
        0xFF62 => 0x2B,                                 // Execute
        0xFF6A => 0x2F,                                 // Help
        0xFF13 => 0x13,                                 // Pause
        0xFF14 => 0x91,                                 // Scroll_Lock
        0xFF7F => 0x90,                                 // Num_Lock
        0xFFE5 => 0x14,                                 // Caps_Lock
        0xFFE1 => 0xA0,                                 // Shift_L
        0xFFE2 => 0xA1,                                 // Shift_R
        0xFFE3 => 0xA2,                                 // Control_L
        0xFFE4 => 0xA3,                                 // Control_R
        0xFFE9 => 0xA4,                                 // Alt_L
        0xFFEA => 0xA5,                                 // Alt_R
        0xFE03 => 0xA5, // ISO_Level3_Shift (AltGr on many layouts) -> VK_RMENU
        0x3C => 0xE2,   // less (extra "<>" key, first keysym) -> VK_OEM_102
        0xFFEB => 0x5B, // Super_L
        0xFFEC => 0x5C, // Super_R
        0xFF67 => 0x5D, // Menu
        0xFFBE..=0xFFD5 => 0x70 + (ks - 0xFFBE) as i32, // F1..F24
        0xFFB0..=0xFFB9 => 0x60 + (ks - 0xFFB0) as i32, // KP_0..KP_9
        // Keypad navigation keysyms: in the standard X11 keymap these
        // are the FIRST keysym of each numpad digit key
        // ([KP_Home, KP_7, ...] — the NumLock-off identity), so
        // without these arms `fetch_keymap` resolves every numpad
        // digit keycode to no VK and numpad input never records.
        // The physical key is the numpad digit either way; playback
        // injects the same keycode, so the NumLock state at playback
        // decides digit-vs-navigation exactly as it did live.
        0xFF9E => 0x60,     // KP_Insert -> NUMPAD0
        0xFF9C => 0x61,     // KP_End -> NUMPAD1
        0xFF99 => 0x62,     // KP_Down -> NUMPAD2
        0xFF9B => 0x63,     // KP_Next -> NUMPAD3
        0xFF96 => 0x64,     // KP_Left -> NUMPAD4
        0xFF9D => 0x65,     // KP_Begin -> NUMPAD5
        0xFF98 => 0x66,     // KP_Right -> NUMPAD6
        0xFF95 => 0x67,     // KP_Home -> NUMPAD7
        0xFF97 => 0x68,     // KP_Up -> NUMPAD8
        0xFF9A => 0x69,     // KP_Prior -> NUMPAD9
        0xFF9F => 0x6E,     // KP_Delete -> DECIMAL
        0xFFBD => 0xBB,     // KP_Equal -> OEM_PLUS
        0xFFAA => 0x6A,     // KP_Multiply
        0xFFAB => 0x6B,     // KP_Add
        0xFFAD => 0x6D,     // KP_Subtract
        0xFFAE => 0x6E,     // KP_Decimal
        0xFFAF => 0x6F,     // KP_Divide
        0xFF0B => 0x0C,     // Clear
        0xFFAC => 0x6C,     // KP_Separator
        0x1008FF12 => 0xAD, // XF86AudioMute
        0x1008FF11 => 0xAE, // XF86AudioLowerVolume
        0x1008FF13 => 0xAF, // XF86AudioRaiseVolume
        0x1008FF17 => 0xB0, // XF86AudioNext
        0x1008FF16 => 0xB1, // XF86AudioPrev
        0x1008FF15 => 0xB2, // XF86AudioStop
        0x1008FF14 => 0xB3, // XF86AudioPlay
        0x1008FF26 => 0xA6, // XF86Back -> BrowserBack
        0x1008FF27 => 0xA7, // XF86Forward -> BrowserForward
        0x1008FF29 => 0xA8, // XF86Refresh -> BrowserRefresh
        0x1008FF28 => 0xA9, // XF86Stop -> BrowserStop
        0x1008FF1B => 0xAA, // XF86Search -> BrowserSearch
        0x1008FF30 => 0xAB, // XF86Favorites -> BrowserFavorites
        0x1008FF18 => 0xAC, // XF86HomePage -> BrowserHome
        0x1008FF19 => 0xB4, // XF86Mail -> LaunchMail
        0x1008FF32 => 0xB5, // XF86AudioMedia -> SelectMedia
        0x1008FF33 => 0xB6, // XF86MyComputer -> LaunchApplication1
        0x1008FF1D => 0xB7, // XF86Calculator -> LaunchApplication2
        // IME mode keysyms (keysymdef.h) -> their VKs; the Japanese
        // Hiragana/Katakana toggle records as VK_KANA (0x15).
        0xFF31 => 0x15, // Hangul -> VK_KANA/VK_HANGUL
        0xFF38 => 0x17, // Hangul_Jeonja -> VK_JUNJA
        0xFF33 => 0x18, // Hangul_End -> VK_FINAL
        0xFF34 => 0x19, // Hangul_Hanja -> VK_HANJA
        0xFF23 => 0x1C, // Henkan_Mode -> VK_IME_CONVERT
        0xFF22 => 0x1D, // Muhenkan -> VK_IME_NONCONVERT
        0xFF21 => 0x1E, // Kanji -> VK_IME_ACCEPT
        0xFF2A => 0x1F, // Zenkaku_Hankaku -> VK_IME_MODECHANGE
        0xFF27 => 0x15, // Hiragana_Katakana -> VK_KANA
        _ => return None,
    })
}

/// Windows VK code -> X11 keysym, for resolving a hotkey chord to a
/// keycode. Generic modifier VKs (0x10/0x11/0x12) resolve to the
/// left-hand keysym, matching [`vk_to_key`]'s injection choice.
fn vk_to_keysym(vk: i32) -> Option<u32> {
    Some(match vk {
        0x41..=0x5A => 0x61 + (vk - 0x41) as u32,
        0x30..=0x39 => vk as u32,
        0x20 => 0x20,
        0xBA => 0x3B,
        0xBB => 0x3D,
        0xBC => 0x2C,
        0xBD => 0x2D,
        0xBE => 0x2E,
        0xBF => 0x2F,
        0xC0 => 0x60,
        0xDB => 0x5B,
        0xDC => 0x5C,
        0xDD => 0x5D,
        0xDE => 0x27,
        0xE2 => 0x3C, // VK_OEM_102 -> less
        0x08 => 0xFF08,
        0x09 => 0xFF09,
        0x0D => 0xFF0D,
        0x1B => 0xFF1B,
        0x2E => 0xFFFF,
        0x2D => 0xFF63,
        0x24 => 0xFF50,
        0x23 => 0xFF57,
        0x21 => 0xFF55,
        0x22 => 0xFF56,
        0x25 => 0xFF51,
        0x26 => 0xFF52,
        0x27 => 0xFF53,
        0x28 => 0xFF54,
        0x29 => 0xFF60, // VK_SELECT
        0x2A => 0xFF61, // VK_PRINT
        0x2B => 0xFF62, // VK_EXECUTE
        0x2C => 0xFF61,
        0x2F => 0xFF6A, // VK_HELP
        0x13 => 0xFF13,
        0x91 => 0xFF14,
        0x90 => 0xFF7F,
        0x14 => 0xFFE5,
        0x10 | 0xA0 => 0xFFE1,
        0xA1 => 0xFFE2,
        0x11 | 0xA2 => 0xFFE3,
        0xA3 => 0xFFE4,
        0x12 | 0xA4 => 0xFFE9,
        0xA5 => 0xFFEA,
        0x5B => 0xFFEB,
        0x5C => 0xFFEC,
        0x5D => 0xFF67,
        0x70..=0x87 => 0xFFBE + (vk - 0x70) as u32,
        0x60..=0x69 => 0xFFB0 + (vk - 0x60) as u32,
        0x6A => 0xFFAA,
        0x6B => 0xFFAB,
        0x6D => 0xFFAD,
        0x6E => 0xFFAE,
        0x6F => 0xFFAF,
        0x0C => 0xFF0B, // VK_CLEAR
        0x6C => 0xFFAC, // VK_SEPARATOR -> KP_Separator
        // Media keys -> XF86 keysyms (portal injection; the X11
        // hotkey grab simply never resolves these on most layouts).
        0xAD => 0x1008FF12, // VolumeMute
        0xAE => 0x1008FF11, // VolumeDown
        0xAF => 0x1008FF13, // VolumeUp
        0xB0 => 0x1008FF17, // MediaNextTrack
        0xB1 => 0x1008FF16, // MediaPrevTrack
        0xB2 => 0x1008FF15, // MediaStop
        0xB3 => 0x1008FF14, // MediaPlayPause
        // Browser/launch keys -> XF86 keysyms (portal injection;
        // mirrors `vk_to_key`'s Key::Other values).
        0xA6 => 0x1008FF26, // BrowserBack -> XF86Back
        0xA7 => 0x1008FF27, // BrowserForward -> XF86Forward
        0xA8 => 0x1008FF29, // BrowserRefresh -> XF86Refresh
        0xA9 => 0x1008FF28, // BrowserStop -> XF86Stop
        0xAA => 0x1008FF1B, // BrowserSearch -> XF86Search
        0xAB => 0x1008FF30, // BrowserFavorites -> XF86Favorites
        0xAC => 0x1008FF18, // BrowserHome -> XF86HomePage
        0xB4 => 0x1008FF19, // LaunchMail -> XF86Mail
        0xB5 => 0x1008FF32, // SelectMedia -> XF86AudioMedia
        0xB6 => 0x1008FF33, // LaunchApplication1 -> XF86MyComputer
        0xB7 => 0x1008FF1D, // LaunchApplication2 -> XF86Calculator
        // IME mode VKs -> X11 Hangul/Henkan keysyms (keysymdef.h);
        // mirrors `vk_to_key`. VK_PROCESSKEY (0xE5) is synthetic on
        // Windows and deliberately stays unmapped.
        0x15 => 0xFF31, // VK_KANA/VK_HANGUL -> Hangul
        0x17 => 0xFF38, // VK_JUNJA -> Hangul_Jeonja
        0x18 => 0xFF33, // VK_FINAL -> Hangul_End
        0x19 => 0xFF34, // VK_HANJA/VK_KANJI -> Hangul_Hanja
        0x1C => 0xFF23, // VK_IME_CONVERT -> Henkan_Mode
        0x1D => 0xFF22, // VK_IME_NONCONVERT -> Muhenkan
        0x1E => 0xFF21, // VK_IME_ACCEPT -> Kanji
        0x1F => 0xFF2A, // VK_IME_MODECHANGE -> Zenkaku_Hankaku
        _ => return None,
    })
}

/// `HotkeyModifiers` (Alt=1 Ctrl=2 Shift=4 Win=8) -> X11 modifier
/// mask bits (Shift=1, Control=4, Mod1/Alt=8, Mod4/Super=64).
/// Unknown bits are dropped — the specified parser can store out-of-range
/// values, and `RegisterHotKey` would reject them; X11 has no bit
/// to map them to.
fn hotkey_mods_to_x11_mask(mods: crate::primitives::HotkeyModifiers) -> u16 {
    let mut mask = 0u16;
    if mods.0 & 1 != 0 {
        mask |= 8; // Alt -> Mod1
    }
    if mods.0 & 2 != 0 {
        mask |= 4; // Control
    }
    if mods.0 & 4 != 0 {
        mask |= 1; // Shift
    }
    if mods.0 & 8 != 0 {
        mask |= 64; // Win -> Mod4 (Super)
    }
    mask
}

/// X11 button detail -> recorded event shape. Buttons 4-7 are the
/// wheel (press-only in X11; the release is not a scroll), 8/9 are
/// the side buttons Windows records as inert `WM_XBUTTON*` (523/524,
/// same as the macOS backend's `Extra`).
fn linux_button_event(detail: u32, down: bool, x: i32, y: i32) -> Option<LinuxRecordedEvent> {
    use MouseEventCodes as C;
    let code = match (detail, down) {
        (1, true) => C::LeftButtonDown,
        (1, false) => C::LeftButtonUp,
        (2, true) => C::MiddleButtonDown,
        (2, false) => C::MiddleButtonUp,
        (3, true) => C::RightButtonDown,
        (3, false) => C::RightButtonUp,
        (8, true) | (9, true) => C::Other(523),
        (8, false) | (9, false) => C::Other(524),
        (4, true) => {
            return Some(LinuxRecordedEvent::Scroll {
                delta: 120,
                horizontal: false,
                x,
                y,
            })
        }
        (5, true) => {
            return Some(LinuxRecordedEvent::Scroll {
                delta: -120,
                horizontal: false,
                x,
                y,
            })
        }
        (6, true) => {
            return Some(LinuxRecordedEvent::Scroll {
                delta: -120,
                horizontal: true,
                x,
                y,
            })
        }
        (7, true) => {
            return Some(LinuxRecordedEvent::Scroll {
                delta: 120,
                horizontal: true,
                x,
                y,
            })
        }
        _ => return None,
    };
    Some(LinuxRecordedEvent::MouseButton { code, x, y })
}

/// Keyboard mapping snapshot: keycode -> VK (from the unshifted
/// keysym) and keysym -> keycode (for hotkey grabs; unshifted
/// position preferred).
struct Keymap {
    min_keycode: u8,
    vk_by_keycode: Vec<Option<i32>>,
    keycode_by_keysym: std::collections::HashMap<u32, u8>,
    /// First keysym of the evdev RALT keycode (108), when in range —
    /// tells a real AltGr layout (ISO_Level3_Shift there) from a
    /// US-style one (Alt_R there); see `rmenu_keysym`.
    ralt_first_keysym: Option<u32>,
    /// Keycodes in the Mod1 (Alt) modifier map.
    mod1_keycodes: Vec<u8>,
}

/// VK for one keycode's keysym chunk: the first keysym that maps.
/// The unshifted identity normally comes first and wins ([a, A] ->
/// VK_A, [1, exclam] -> VK_1); scanning past unmapped entries covers
/// layouts whose first keysym has no VK but a later level does
/// (dead-key-first international layouts, keypad variants).
fn vk_for_keysym_chunk(chunk: &[u32]) -> Option<i32> {
    chunk.iter().copied().find_map(keysym_to_vk)
}

/// Keysym to inject for VK_RMENU (right Alt) for the live layout.
/// On international layouts the right-Alt keycode carries
/// `ISO_Level3_Shift` (AltGr) instead of `Alt_R`: injecting `Alt_R`
/// there binds a spare keycode that is in no modifier map, so the
/// level-3 shift never engages and every recorded AltGr chord
/// (AltGr+E for the euro sign) plays back as the plain key. The
/// reverse mistake is just as real: a US keymap still contains an
/// `ISO_Level3_Shift` on the virtual LVL3 keycode, so "prefer
/// level3 whenever present" would turn US right-Alt into a level-3
/// shift and break Alt shortcuts. Decide from the RALT keycode's
/// own identity first (evdev 108); off-evdev keycode sets fall back
/// to whether a real `Alt_R` sits in the Mod1 map.
fn rmenu_keysym(ralt_first_keysym: Option<u32>, alt_r_in_mod1: bool, has_level3: bool) -> u32 {
    match ralt_first_keysym {
        Some(0xFE03) => 0xFE03, // ISO_Level3_Shift (AltGr)
        Some(0xFFEA) => 0xFFEA, // Alt_R
        _ if alt_r_in_mod1 => 0xFFEA,
        _ if has_level3 => 0xFE03,
        _ => 0xFFEA,
    }
}

/// Resolve [`rmenu_keysym`] against the live X11 keymap. Falls back
/// to `Alt_R` when the display/keymap cannot be read (enigo will
/// no-op or bind a spare keycode exactly as before).
fn resolve_rmenu_keysym() -> u32 {
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return 0xFFEA;
    };
    match fetch_keymap(&conn) {
        Some(keymap) => keymap.rmenu_keysym(),
        None => 0xFFEA,
    }
}

fn fetch_keymap(conn: &RustConnection) -> Option<Keymap> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let reply = conn
        .get_keyboard_mapping(min, max - min + 1)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(reply.keysyms_per_keycode.max(1));
    let mut vk_by_keycode = Vec::new();
    let mut keycode_by_keysym = std::collections::HashMap::new();
    for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
        let keycode = min + i as u8;
        // First non-NoSymbol keysym is the unshifted identity; a
        // keycode whose first slot is NoSymbol but later slots are
        // populated (some modifier/keypad layouts) still resolves.
        let base = chunk.iter().copied().find(|&ks| ks != 0);
        vk_by_keycode.push(vk_for_keysym_chunk(chunk));
        if let Some(ks) = base {
            keycode_by_keysym.entry(ks).or_insert(keycode);
        }
        for &ks in chunk {
            if ks != 0 {
                keycode_by_keysym.entry(ks).or_insert(keycode);
            }
        }
    }
    // evdev RALT = keycode 108; its first keysym identifies the
    // layout family for `rmenu_keysym`. Mod1 keycodes come from the
    // modifier map (8 groups: Shift, Lock, Control, Mod1..Mod5).
    let ralt_first_keysym = usize::from(108u8.checked_sub(min).unwrap_or(u8::MAX))
        .checked_mul(per)
        .and_then(|i| reply.keysyms.get(i).copied())
        .filter(|&ks| ks != 0);
    let mod1_keycodes = conn
        .get_modifier_mapping()
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| {
            let per_mod = usize::from(reply.keycodes_per_modifier());
            reply
                .keycodes
                .chunks(per_mod.max(1))
                .nth(3) // Mod1
                .map(|group| group.iter().copied().filter(|&kc| kc != 0).collect())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    Some(Keymap {
        min_keycode: min,
        vk_by_keycode,
        keycode_by_keysym,
        ralt_first_keysym,
        mod1_keycodes,
    })
}

impl Keymap {
    fn vk_for_keycode(&self, keycode: u32) -> Option<i32> {
        let idx = usize::try_from(keycode)
            .ok()?
            .checked_sub(usize::from(self.min_keycode))?;
        self.vk_by_keycode.get(idx).copied().flatten()
    }
    /// Keysym this layout's right-Alt key carries — see the free
    /// [`rmenu_keysym`] for the decision rules.
    fn rmenu_keysym(&self) -> u32 {
        let alt_r_in_mod1 = self
            .keycode_by_keysym
            .get(&0xFFEA)
            .is_some_and(|kc| self.mod1_keycodes.contains(kc));
        rmenu_keysym(
            self.ralt_first_keysym,
            alt_r_in_mod1,
            self.keycode_by_keysym.contains_key(&0xFE03),
        )
    }
    fn keycode_for_vk(&self, vk: i32) -> Option<u8> {
        if vk == 0xA5 {
            // VK_RMENU: grab the key this layout actually has
            // (AltGr vs Alt_R — see `rmenu_keysym`).
            if let Some(kc) = self.keycode_by_keysym.get(&self.rmenu_keysym()) {
                return Some(*kc);
            }
        }
        self.keycode_by_keysym.get(&vk_to_keysym(vk)?).copied()
    }
}

/// `true` when there is no X11 display to record/grab/block
/// through. Either way the session diagnostic fires once: without
/// `DISPLAY` it explains the unavailability (Wayland-native vs
/// headless), with one it still warns under XWayland, where these
/// paths succeed but only observe XWayland clients.
fn display_unavailable(_what: &str) -> bool {
    warn_session_once();
    std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty())
}

/// RAII global-input recorder, mirroring the macOS
/// `MacInputRecorder` shape (`set_event_handler` + `start` -> bool
/// + `stop`/drop). On X11/XWayland it is XInput2 raw events on a
/// dedicated thread; on Wayland-native (or
/// `OPENRECORDER_WAYLAND_PORTAL=1`) it is the InputCapture portal
/// session in `linux_wayland_input_capture.rs` — barrier-triggered
/// and input-diverting, not X11-equivalent (see that module).
pub struct LinuxInputRecorder {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether the capture thread's stop drain delivers queued
    /// input past the accepting gate. `true` for a plain stop (the
    /// stop-trigger tail must reach the caller's trim); set
    /// `false` by `stop_discard_queued` when stopping from pause,
    /// where queued input occurred while the gate was closed and
    /// no trim follows.
    stop_deliver_queued: std::sync::Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    handler: Option<std::sync::Arc<dyn Fn(LinuxRecordedEvent, i64) + Send + Sync>>,
    portal: Option<PortalInputCapture>,
    /// Session gate (`Recorder::accepting_flag`): `true` iff
    /// recording && !paused. Checked at capture time so input
    /// during pause/after stop is never delivered — the Linux
    /// counterpart of the Windows LL-hook proc gate. `None`
    /// (watch_any_input, tests) delivers everything.
    accepting: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Drain barrier into the X11 capture thread (see
    /// [`LinuxInputRecorder::flush_deliver`]).
    flush_tx: Option<std::sync::mpsc::Sender<CaptureFlush>>,
    capture_thread: Option<std::thread::ThreadId>,
}

/// One drain-barrier request to the X11 capture thread: process
/// every event the X server has already queued, then ack.
/// `deliver` events bypass the accepting gate (they occurred
/// before the pause/stop mark that closed it — the pause/stop
/// trigger itself is in that queue, and the caller's trim must
/// see it as the tail); discard mode drops them through the
/// closed gate (the resume click queued before the gate reopens
/// must not record as a stray button-up).
struct CaptureFlush {
    deliver: bool,
    ack: std::sync::mpsc::Sender<()>,
}

/// Deliver one captured event unless the session gate is closed.
/// `force` is the drain/stop path: events queued before the gate
/// closed still deliver, mirroring the Windows hook channel
/// (accepted at enqueue time, drained before the trim).
fn deliver_captured(
    handler: &dyn Fn(LinuxRecordedEvent, i64),
    accepting: Option<&std::sync::atomic::AtomicBool>,
    force: bool,
    ev: LinuxRecordedEvent,
    event_ms: i64,
) {
    if force || accepting.is_none_or(|f| f.load(Ordering::Acquire)) {
        // Contain handler panics: the capture thread must survive a
        // bad consumer the way the Windows dispatcher does.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(ev, event_ms)));
    }
}

/// Press/release pairing for the Linux capture paths (the X11
/// capture thread and the Wayland portal mapper, which
/// normalizes evdev buttons to the X11 detail numbering).
///
/// The shared `Recorder` only suppresses an orphan release in its
/// start/resume window; that window closes on the first recorded
/// press, so a key/button pressed before recording started (or
/// while paused, or on another X screen where its press position
/// is withheld) and released after some other recorded press
/// landed in the macro as a stray release with no press to pair
/// with — playback then fires a button/key-up the user never
/// recorded a down for. The capture thread knows whether each
/// press was actually delivered (gate open / drain-forced, and
/// for buttons a usable pointer position), so it drops a release
/// whose press never delivered. A press delivered before a pause
/// and released after resume still pairs: the delivered flag
/// survives the pause, and the release is processed (clearing
/// state) even when the closed gate drops its delivery.
///
/// Side buttons 8/9 both record as the same inert code pair
/// (523/524), so a back+forward chord would otherwise record
/// down,down,up,up and the shared pairing would synthesize a
/// release between the presses and leave the last release an
/// orphan; delivered side presses are refcounted into one pair.
/// Likewise two keycodes can share one VK (Return / KP_Enter):
/// the release only emits once no delivered keycode with that VK
/// remains down. Auto-repeat presses re-emit (the recorded stream
/// carries repeat downs) without disturbing the pairing state.
///
/// Disabled when there is no accepting gate (`watch_any_input`):
/// there any physical activity counts, including releasing a
/// button held before the watch started.
#[derive(Default)]
pub(super) struct CapturePairing {
    enabled: bool,
    /// (keycode, vk, press_delivered)
    keys_down: Vec<(u32, i32, bool)>,
    /// (button detail, press_delivered)
    buttons_down: Vec<(u32, bool)>,
}

impl CapturePairing {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Default::default()
        }
    }

    /// Record a key press; `delivered` is whether the down will
    /// reach the handler (gate open or drain-forced). A repeat
    /// press never clears an earlier delivered flag: the recorded
    /// down still needs its release to pair.
    pub(super) fn key_press(&mut self, keycode: u32, vk: i32, delivered: bool) {
        if !self.enabled {
            return;
        }
        match self.keys_down.iter_mut().find(|(kc, _, _)| *kc == keycode) {
            Some(slot) => {
                slot.1 = vk;
                slot.2 |= delivered;
            }
            None => self.keys_down.push((keycode, vk, delivered)),
        }
    }

    /// Whether a key release should emit: only when its press
    /// delivered and no other delivered keycode with the same VK
    /// is still down. Clears the keycode either way.
    pub(super) fn key_release(&mut self, keycode: u32, vk: i32) -> bool {
        if !self.enabled {
            return true;
        }
        let Some(pos) = self.keys_down.iter().position(|(kc, _, _)| *kc == keycode) else {
            return false;
        };
        let (_, _, delivered) = self.keys_down.remove(pos);
        delivered
            && !self
                .keys_down
                .iter()
                .any(|(_, other_vk, other_delivered)| *other_vk == vk && *other_delivered)
    }

    /// Record a button press and whether it should emit.
    /// `delivered` is whether the press can reach the handler
    /// (gate open or drain-forced, pointer position usable).
    /// A delivered side press emits only when no delivered side
    /// press is already down (see the type docs).
    pub(super) fn button_press(&mut self, detail: u32, delivered: bool) -> bool {
        if !self.enabled {
            return true;
        }
        let side_already_down = matches!(detail, 8 | 9)
            && self
                .buttons_down
                .iter()
                .any(|(d, down_delivered)| matches!(d, 8 | 9) && *down_delivered);
        match self.buttons_down.iter_mut().find(|(d, _)| *d == detail) {
            Some(slot) => slot.1 |= delivered,
            None => self.buttons_down.push((detail, delivered)),
        }
        delivered && !side_already_down
    }

    /// Whether a button release should emit: only when its press
    /// delivered (and, for side buttons, it is the last delivered
    /// side press still down). Clears the detail either way.
    pub(super) fn button_release(&mut self, detail: u32) -> bool {
        if !self.enabled {
            return true;
        }
        let Some(pos) = self.buttons_down.iter().position(|(d, _)| *d == detail) else {
            return false;
        };
        let (_, delivered) = self.buttons_down.remove(pos);
        delivered
            && !(matches!(detail, 8 | 9)
                && self
                    .buttons_down
                    .iter()
                    .any(|(d, down_delivered)| matches!(d, 8 | 9) && *down_delivered))
    }

    /// Forget every tracked press: the portal capture was
    /// deactivated, so releases may have gone to the desktop
    /// unseen and the tracked state is stale (a banked delivered
    /// flag would suppress a later same-VK/side release, and a
    /// still-held key's release after re-activation would pair
    /// with a press from before the desktop interlude).
    pub(super) fn clear(&mut self) {
        self.keys_down.clear();
        self.buttons_down.clear();
    }
}

/// Maps X server event timestamps (u32 ms, wrapping, server epoch)
/// into the `tick_count` domain. Anchored at the first event:
/// both clocks are monotonic milliseconds, so a fixed offset (with
/// wrapping subtraction) stays exact for a recording session.
/// Without this, events were stamped at handler dispatch — the
/// auto-repeat pending-release hold (up to ~30 ms) and any queue
/// backlog landed inside the recorded DELAYs.
#[derive(Default)]
struct ServerClock {
    anchor: Option<(u32, i64)>,
}

impl ServerClock {
    fn map(&mut self, server_ms: u32) -> i64 {
        let (anchor_server, anchor_tick) = *self
            .anchor
            .get_or_insert_with(|| (server_ms, monotonic_tick_ms()));
        anchor_tick + i64::from(server_ms.wrapping_sub(anchor_server) as i32)
    }
}

impl Default for LinuxInputRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxInputRecorder {
    pub fn new() -> Self {
        Self {
            stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stop_deliver_queued: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            join: None,
            handler: None,
            portal: None,
            accepting: None,
            flush_tx: None,
            capture_thread: None,
        }
    }

    /// Install the session gate checked at capture time (see the
    /// `accepting` field). Call before `start`.
    pub fn set_accepting_flag(&mut self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.accepting = Some(flag);
    }

    /// Drain barrier, deliver mode: block until the X11 capture
    /// thread has delivered every event queued before this call
    /// (bypassing the accepting gate). The pause path closes the
    /// gate, flushes, then trims — so the trim removes the
    /// pause-triggering event, not an earlier legitimate one the
    /// async capture thread had not delivered yet. No-op on the
    /// portal path (no barrier into the EIS reader; the gate
    /// still drops paused input there) and when not running.
    pub fn flush_deliver(&self) {
        self.flush(true);
    }

    /// Drain barrier, discard mode: block until queued events are
    /// processed through the (closed) gate and dropped. The
    /// resume path flushes BEFORE reopening the gate so the
    /// resume click's queued button-up cannot record stray.
    pub fn flush_discard(&self) {
        self.flush(false);
    }

    fn flush(&self, deliver: bool) {
        let Some(tx) = &self.flush_tx else { return };
        // The handler runs on the capture thread; a flush from
        // inside it would wait for itself.
        if self.capture_thread == Some(std::thread::current().id()) {
            return;
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
        if tx
            .send(CaptureFlush {
                deliver,
                ack: ack_tx,
            })
            .is_ok()
        {
            // Bounded: a wedged capture thread must not hang the
            // pause/resume caller (the trim then runs as before).
            let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(2));
        }
    }

    /// The handler receives each event with its event-time stamp
    /// in the `tick_count` domain (X11: the server timestamp
    /// mapped at capture; portal: capture-thread receipt), so
    /// recorded DELAYs measure event-to-event time even when
    /// delivery is deferred (auto-repeat release folding, queue
    /// backlog, handler lock contention).
    pub fn set_event_handler(
        &mut self,
        handler: impl Fn(LinuxRecordedEvent, i64) + Send + Sync + 'static,
    ) {
        self.handler = Some(std::sync::Arc::new(handler));
    }

    /// Connect and start capturing. On Wayland-native this blocks
    /// on the InputCapture consent dialog and arms the pointer
    /// barriers; `false` on denial/failure. On X11, `false` when
    /// there is no usable display or the server lacks XInput2.
    /// Either way the caller treats `false` like the specified
    /// `Start()` returning false, never a silent empty recording.
    pub fn start(&mut self) -> bool {
        if self.join.is_some() || self.portal.is_some() {
            return true;
        }
        if portal_enabled() {
            warn_session_once();
            let inner = match &self.handler {
                Some(h) => std::sync::Arc::clone(h),
                None => std::sync::Arc::new(|_, _| {}),
            };
            // Gate at delivery: paused/stopped input never reaches
            // the session. (No drain barrier on this path — see
            // `flush_deliver`.)
            let accepting = self.accepting.clone();
            // The mapper also needs the gate: a press the gate
            // drops (paused) must not pair with its release
            // after resume (see `CapturePairing`).
            let mapper_accepting = accepting.clone();
            let handler: std::sync::Arc<dyn Fn(LinuxRecordedEvent, i64) + Send + Sync> =
                std::sync::Arc::new(move |ev, event_ms| {
                    deliver_captured(&*inner, accepting.as_deref(), false, ev, event_ms)
                });
            let token_path = crate::settings_store::config_dir()
                .map(|d| d.join("wayland-inputcapture-restore-token"));
            return match PortalInputCapture::start(handler, mapper_accepting, token_path) {
                Ok(portal) => {
                    forget_pending_warning_key("portal-input-capture-start");
                    self.portal = Some(portal);
                    true
                }
                Err(e) => {
                    warn_pending_once(
                        "portal-input-capture-start",
                        &format!(
                            "openrecorder: warning: Wayland input recording unavailable \
                             ({e}) — enable XWayland or use an X11 session, or check \
                             that the desktop provides the InputCapture portal and \
                             grant its consent dialog"
                        ),
                    );
                    false
                }
            };
        }
        self.start_x11()
    }

    /// X11-only start, for `watch_any_input`: a barrier-triggered
    /// portal capture that diverts desktop input is the wrong
    /// semantics for "wait until the user touches something", so
    /// the watch reports unsupported on Wayland-native instead of
    /// popping a capture consent dialog.
    fn start_x11(&mut self) -> bool {
        if self.join.is_some() {
            return true;
        }
        if display_unavailable("input recording") {
            return false;
        }
        let handler = match &self.handler {
            Some(h) => std::sync::Arc::clone(h),
            None => std::sync::Arc::new(|_, _| {}),
        };
        self.stop.store(false, Ordering::SeqCst);
        self.stop_deliver_queued.store(true, Ordering::SeqCst);
        let stop = std::sync::Arc::clone(&self.stop);
        let stop_deliver_queued = std::sync::Arc::clone(&self.stop_deliver_queued);
        let accepting = self.accepting.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
        let (flush_tx, flush_rx) = std::sync::mpsc::channel::<CaptureFlush>();
        let spawned = std::thread::Builder::new()
            .name("LinuxInputRecorder".into())
            .spawn(move || {
                capture_loop(
                    stop,
                    stop_deliver_queued,
                    handler,
                    accepting,
                    flush_rx,
                    ready_tx,
                )
            });
        match spawned {
            Ok(join) => match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(true) => {
                    self.capture_thread = Some(join.thread().id());
                    self.flush_tx = Some(flush_tx);
                    self.join = Some(join);
                    true
                }
                _ => {
                    self.stop.store(true, Ordering::SeqCst);
                    let _ = join.join();
                    false
                }
            },
            Err(_) => false,
        }
    }

    /// Portal capture status when recording through InputCapture,
    /// `None` on the X11 path. Lets callers distinguish armed
    /// (waiting for a barrier cross) from actively capturing, and
    /// surface revocation instead of a silently dead recording.
    pub fn portal_status(&self) -> Option<PortalCaptureStatus> {
        self.portal.as_ref().map(|p| p.status())
    }

    pub fn stop(&mut self) {
        self.stop_inner(true);
    }

    /// Stop from PAUSE: queued input occurred while the accepting
    /// gate was closed (held-key auto-repeat, typing right before
    /// the abort chord) and the caller runs no trim for a paused
    /// stop — delivering the backlog past the gate would land it
    /// in the macro untrimmed. The stop drain drops it through
    /// the closed gate instead, like `flush_discard` on resume.
    /// (Portal path already gates at delivery; same call.)
    pub fn stop_discard_queued(&mut self) {
        self.stop_inner(false);
    }

    fn stop_inner(&mut self, deliver_queued: bool) {
        if let Some(mut portal) = self.portal.take() {
            portal.stop();
        }
        self.flush_tx = None;
        self.capture_thread = None;
        // The capture thread drains already-queued input before
        // exiting. Plain stop bypasses the gate so the
        // stop-triggering event reaches the handler before this
        // join returns and the caller's trim sees it as the tail;
        // discard stop (from pause) drops it through the gate.
        // Publish the mode BEFORE the stop flag so the capture
        // thread can never observe stop without it.
        self.stop_deliver_queued
            .store(deliver_queued, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            // A handler that stops its own recorder must not join
            // itself; the thread exits on the stop flag regardless.
            if join.thread().id() != std::thread::current().id() {
                let _ = join.join();
            }
        }
    }
}

impl Drop for LinuxInputRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture_loop(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop_deliver_queued: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handler: std::sync::Arc<dyn Fn(LinuxRecordedEvent, i64) + Send + Sync>,
    accepting: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    flush_rx: std::sync::mpsc::Receiver<CaptureFlush>,
    ready_tx: std::sync::mpsc::Sender<bool>,
) {
    use x11rb::protocol::xinput::{ConnectionExt as _, EventMask as XiMask, XIEventMask};
    use x11rb::protocol::Event;

    let setup = (|| -> Option<(RustConnection, u32, Keymap)> {
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen_num].root;
        // XInput 2.0 is the floor for raw events.
        let ver = conn.xinput_xi_query_version(2, 0).ok()?.reply().ok()?;
        if ver.major_version < 2 {
            return None;
        }
        let mask = XIEventMask::RAW_KEY_PRESS
            | XIEventMask::RAW_KEY_RELEASE
            | XIEventMask::RAW_BUTTON_PRESS
            | XIEventMask::RAW_BUTTON_RELEASE
            | XIEventMask::RAW_MOTION;
        // deviceid 1 = XIAllMasterDevices; raw events must be
        // selected on the root window.
        conn.xinput_xi_select_events(
            root,
            &[XiMask {
                deviceid: 1,
                mask: vec![mask],
            }],
        )
        .ok()?
        .check()
        .ok()?;
        let keymap = fetch_keymap(&conn)?;
        Some((conn, root, keymap))
    })();
    let Some((conn, root, keymap)) = setup else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = ready_tx.send(true);

    // `force` bypasses the accepting gate for events queued
    // before it closed (flush-deliver / stop drain).
    let mut server_clock = ServerClock::default();
    macro_rules! emit {
        ($ev:expr, $force:expr, $event_ms:expr) => {
            deliver_captured(&*handler, accepting.as_deref(), $force, $ev, $event_ms)
        };
    }
    // Raw events arrive for input on other X screens too, but
    // their coordinates are not in this root's space (see
    // `pointer_position`): skip those events instead of
    // recording bogus positions, warning once per other-screen
    // episode and re-arming when the pointer returns. A failed
    // query keeps the old silent skip and neither warns nor
    // re-arms — it says nothing about which screen the pointer
    // is on.
    let mut pointer_other_screen = false;
    let mut pointer = |conn: &RustConnection| -> Option<(i32, i32)> {
        let r = conn.query_pointer(root).ok()?.reply().ok()?;
        match pointer_position(r.same_screen, r.root_x, r.root_y) {
            Some(pos) => {
                if pointer_other_screen {
                    pointer_other_screen = false;
                    forget_pending_warning_key(POINTER_OTHER_SCREEN_KEY);
                }
                Some(pos)
            }
            None => {
                if !pointer_other_screen {
                    pointer_other_screen = true;
                    warn_pending_once(POINTER_OTHER_SCREEN_KEY, POINTER_OTHER_SCREEN_MSG);
                }
                None
            }
        }
    };

    // Auto-repeat: without XKB detectable-auto-repeat the server
    // emits release+press pairs for a held key. Windows LL hooks
    // report repeated KeyDown with NO intervening KeyUp, so a
    // release immediately followed (same keycode, same timestamp,
    // or XIKeyRepeat flag on the press) by a press is folded into
    // one repeated KeyDown. The pending release is flushed by the
    // next unrelated event or after a short timeout.
    // keycode, server time, since, mapped event_ms (the release's
    // own stamp — delivery may lag it by the fold window).
    let mut pending_release: Option<(u32, u32, std::time::Instant, i64)> = None;
    let mut last_pos: Option<(i32, i32)> = None;
    // Press/release pairing (see `CapturePairing`): only for a
    // recording session (accepting gate present), never for
    // `watch_any_input`.
    let mut pairing = CapturePairing::new(accepting.is_some());
    let accepting_ref = &accepting;
    let will_deliver = move |force: bool| {
        force
            || match accepting_ref {
                None => true,
                Some(f) => f.load(Ordering::Acquire),
            }
    };

    // One raw event -> zero/one delivered events. A macro so the
    // normal loop, the flush drain and the stop drain share the
    // auto-repeat folding and the pending-release ordering.
    macro_rules! process {
        ($event:expr, $force:expr) => {{
            let event = $event;
            let force = $force;
            // A pending release that this event does not fold into a
            // repeat must be delivered first, preserving order.
            let folds = matches!(&event, Event::XinputRawKeyPress(e)
                if pending_release.is_some_and(|(kc, t, _, _)| kc == e.detail
                    && (t == e.time || u32::from(e.flags) & (1 << 16) != 0)));
            if !folds {
                if let Some((keycode, _, _, event_ms)) = pending_release.take() {
                    if let Some(vk) = keymap.vk_for_keycode(keycode) {
                        if pairing.key_release(keycode, vk) {
                            emit!(LinuxRecordedEvent::Key { vk, down: false }, force, event_ms);
                        }
                    }
                }
            }
            match event {
                Event::XinputRawKeyPress(e) => {
                    if folds {
                        pending_release = None;
                    }
                    if let Some(vk) = keymap.vk_for_keycode(e.detail) {
                        pairing.key_press(e.detail, vk, will_deliver(force));
                        let event_ms = server_clock.map(e.time);
                        emit!(LinuxRecordedEvent::Key { vk, down: true }, force, event_ms);
                    }
                }
                Event::XinputRawKeyRelease(e) => {
                    let event_ms = server_clock.map(e.time);
                    pending_release =
                        Some((e.detail, e.time, std::time::Instant::now(), event_ms));
                }
                Event::XinputRawButtonPress(e) => {
                    let pos = pointer(&conn);
                    if let Some((x, y)) = pos {
                        last_pos = Some((x, y));
                    }
                    // Pairing is tracked even when the press cannot
                    // emit (no usable pointer position — other X
                    // screen or a failed query — or a closed gate),
                    // so its later release drops instead of
                    // recording as an orphan. Wheel presses are
                    // scrolls, not paired buttons.
                    let paired = matches!(
                        linux_button_event(e.detail, true, 0, 0),
                        Some(LinuxRecordedEvent::MouseButton { .. })
                    );
                    let emit_press = !paired
                        || pairing.button_press(e.detail, pos.is_some() && will_deliver(force));
                    if let Some((x, y)) = pos {
                        if emit_press {
                            if let Some(ev) = linux_button_event(e.detail, true, x, y) {
                                let event_ms = server_clock.map(e.time);
                                emit!(ev, force, event_ms);
                            }
                        }
                    }
                }
                Event::XinputRawButtonRelease(e) => {
                    let pos = pointer(&conn);
                    if let Some((x, y)) = pos {
                        last_pos = Some((x, y));
                    }
                    // Clear pairing even when this release cannot
                    // emit (pointer on another screen): the button
                    // is physically up, and a stale delivered flag
                    // would pair the next press's release wrongly.
                    let paired = matches!(
                        linux_button_event(e.detail, false, 0, 0),
                        Some(LinuxRecordedEvent::MouseButton { .. })
                    );
                    let emit_release = !paired || pairing.button_release(e.detail);
                    if let Some((x, y)) = pos {
                        if emit_release {
                            if let Some(ev) = linux_button_event(e.detail, false, x, y) {
                                let event_ms = server_clock.map(e.time);
                                emit!(ev, force, event_ms);
                            }
                        }
                    }
                }
                Event::XinputRawMotion(e) => {
                    if let Some(pos) = pointer(&conn) {
                        if last_pos != Some(pos) {
                            last_pos = Some(pos);
                            let event_ms = server_clock.map(e.time);
                            emit!(
                                LinuxRecordedEvent::MouseMove { x: pos.0, y: pos.1 },
                                force,
                                event_ms
                            );
                        }
                    }
                }
                _ => {}
            }
        }};
    }

    while !stop.load(Ordering::SeqCst) {
        // Drain barrier (pause/resume): process everything the
        // server has already queued, then ack. Deliver mode
        // bypasses the just-closed gate; discard mode drops
        // through it and clears a pending release so a key
        // released while paused cannot emit after resume.
        if let Ok(req) = flush_rx.try_recv() {
            for _ in 0..100_000 {
                match conn.poll_for_event() {
                    Ok(Some(ev)) => process!(ev, req.deliver),
                    _ => break,
                }
            }
            if !req.deliver {
                // Clear the pairing state with the discarded
                // release, or a stale delivered flag would
                // suppress/pair a later same-VK keycode wrongly.
                if let Some((keycode, _, _, _)) = pending_release.take() {
                    if let Some(vk) = keymap.vk_for_keycode(keycode) {
                        let _ = pairing.key_release(keycode, vk);
                    }
                }
            }
            let _ = req.ack.send(());
            continue;
        }
        let event = match conn.poll_for_event() {
            Ok(Some(ev)) => Some(ev),
            Ok(None) => None,
            Err(_) => break, // connection died; nothing more to capture
        };
        let Some(event) = event else {
            if let Some((keycode, _, since, event_ms)) = pending_release {
                if since.elapsed() > std::time::Duration::from_millis(30) {
                    pending_release = None;
                    if let Some(vk) = keymap.vk_for_keycode(keycode) {
                        if pairing.key_release(keycode, vk) {
                            emit!(LinuxRecordedEvent::Key { vk, down: false }, false, event_ms);
                        }
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            continue;
        };
        process!(event, false);
    }
    // Stop drain: input already queued by the server (the
    // stop-triggering click/key above all) must reach the handler
    // before `stop()`'s join returns — the caller's trim assumes
    // it is the tail, and discarding the queue here made the trim
    // eat an earlier legitimate command. Gate bypassed: these
    // events occurred before the stop mark closed it. Discard
    // stop (from pause, `stop_discard_queued`) is the inverse:
    // the queue occurred while the gate was already closed and
    // no trim follows, so it drops through the gate.
    let deliver_queued = stop_deliver_queued.load(Ordering::SeqCst);
    for _ in 0..100_000 {
        match conn.poll_for_event() {
            Ok(Some(ev)) => process!(ev, deliver_queued),
            _ => break,
        }
    }
    // Flush a release still pending at stop so a held-then-released
    // key never leaves a dangling KeyDown in the recording. In
    // discard mode the release happened while paused — dropping
    // it matches the gate (and the resume keyup suppression).
    if deliver_queued {
        if let Some((keycode, _, _, event_ms)) = pending_release.take() {
            if let Some(vk) = keymap.vk_for_keycode(keycode) {
                if pairing.key_release(keycode, vk) {
                    emit!(LinuxRecordedEvent::Key { vk, down: false }, true, event_ms);
                }
            }
        }
    }
}

// ---- global hotkeys (XGrabKey) ----

enum HotkeyOp {
    Register {
        vk: i32,
        mods: crate::primitives::HotkeyModifiers,
        callback: Box<dyn FnMut() + Send>,
        reply: Option<std::sync::mpsc::Sender<bool>>,
    },
    Unregister {
        vk: i32,
        mods: crate::primitives::HotkeyModifiers,
    },
    UnregisterAll,
}

struct HotkeyClient {
    tx: std::sync::mpsc::Sender<HotkeyOp>,
    thread_id: std::thread::ThreadId,
}

impl HotkeyClient {
    fn spawn() -> Option<Self> {
        if display_unavailable("global hotkeys") {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel::<HotkeyOp>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
        let join = std::thread::Builder::new()
            .name("LinuxHotkeys".into())
            .spawn(move || hotkey_loop(rx, ready_tx))
            .ok()?;
        let thread_id = join.thread().id();
        match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(true) => {
                // Detached: lives for the host's lifetime like the
                // Windows hotkey pump; grabs die with the connection
                // when the process exits.
                std::mem::forget(join);
                Some(Self { tx, thread_id })
            }
            _ => {
                drop(tx);
                let _ = join.join();
                None
            }
        }
    }

    fn register(
        &self,
        vk: i32,
        mods: crate::primitives::HotkeyModifiers,
        callback: Box<dyn FnMut() + Send>,
    ) -> bool {
        if std::thread::current().id() == self.thread_id {
            // Called from inside a hotkey callback: the loop cannot
            // answer its own request. Queue it and report optimistic
            // success (the grab itself is still attempted).
            return self
                .tx
                .send(HotkeyOp::Register {
                    vk,
                    mods,
                    callback,
                    reply: None,
                })
                .is_ok();
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        if self
            .tx
            .send(HotkeyOp::Register {
                vk,
                mods,
                callback,
                reply: Some(reply_tx),
            })
            .is_err()
        {
            return false;
        }
        reply_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or(false)
    }
}

struct HotkeyEntry {
    vk: i32,
    mods: crate::primitives::HotkeyModifiers,
    keycode: u8,
    mask: u16,
    callback: Box<dyn FnMut() + Send>,
}

/// Lock (Caps) and Mod2 (NumLock on standard layouts) variants are
/// grabbed too, so the chord works with those toggles on — the
/// standard X11 hotkey practice; `RegisterHotKey` is likewise
/// unaffected by Caps/NumLock state.
const HOTKEY_MASK_VARIANTS: [u16; 4] = [0, 2, 16, 2 | 16];

fn hotkey_loop(rx: std::sync::mpsc::Receiver<HotkeyOp>, ready_tx: std::sync::mpsc::Sender<bool>) {
    use x11rb::protocol::Event;

    let setup = (|| -> Option<(RustConnection, u32, Keymap)> {
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen_num].root;
        // Passive-grab delivery goes to the grab window only for
        // clients selecting KeyPress there (verified under Xvfb:
        // without this selection the grab activates but no event
        // ever arrives).
        conn.change_window_attributes(
            root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::KEY_PRESS),
        )
        .ok()?
        .check()
        .ok()?;
        let keymap = fetch_keymap(&conn)?;
        Some((conn, root, keymap))
    })();
    let Some((conn, root, keymap)) = setup else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = ready_tx.send(true);

    let mut entries: Vec<HotkeyEntry> = Vec::new();
    loop {
        // Drain ops first so a registration reply is never stuck
        // behind a stream of key events.
        loop {
            match rx.try_recv() {
                Ok(HotkeyOp::Register {
                    vk,
                    mods,
                    callback,
                    reply,
                }) => {
                    let ok =
                        register_hotkey(&conn, root, &keymap, &mut entries, vk, mods, callback);
                    if let Some(reply) = reply {
                        let _ = reply.send(ok);
                    }
                }
                Ok(HotkeyOp::Unregister { vk, mods }) => {
                    // Effective-chord match, mirroring the register
                    // duplicate check: an alias spelling of the
                    // armed chord unregisters it instead of leaving
                    // the grab squatting the chord.
                    if let Some(pos) = entries.iter().position(|e| {
                        canonical_hotkey_vk(e.vk) == canonical_hotkey_vk(vk)
                            && e.mods == mods.canonical()
                    }) {
                        let e = entries.remove(pos);
                        ungrab_hotkey(&conn, root, &e);
                    }
                }
                Ok(HotkeyOp::UnregisterAll) => {
                    for e in entries.drain(..) {
                        ungrab_hotkey(&conn, root, &e);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        match conn.poll_for_event() {
            Ok(Some(Event::KeyPress(e))) => {
                // Strip Caps/NumLock and button bits; what remains
                // must equal the grabbed modifier mask exactly.
                let state = u16::from(e.state) & !(2 | 16 | 0x1F00);
                for entry in entries.iter_mut() {
                    if entry.keycode == e.detail && entry.mask == state {
                        let cb = &mut entry.callback;
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(2)),
            Err(_) => return,
        }
    }
}

fn register_hotkey(
    conn: &RustConnection,
    root: u32,
    keymap: &Keymap,
    entries: &mut Vec<HotkeyEntry>,
    vk: i32,
    mods: crate::primitives::HotkeyModifiers,
    callback: Box<dyn FnMut() + Send>,
) -> bool {
    use x11rb::protocol::xproto::{GrabMode, ModMask};
    // The X11 mask drops stray stored bits, so the duplicate
    // check and the stored entry use the canonical chord.
    let mods = mods.canonical();
    // Alias VK spellings resolve to the same keycode/grab, so the
    // duplicate check compares the effective chord instead of
    // relying on the second grab failing at the X server.
    if entries
        .iter()
        .any(|e| canonical_hotkey_vk(e.vk) == canonical_hotkey_vk(vk) && e.mods == mods)
    {
        return false; // already ours — RegisterHotKey fails the same way
    }
    let Some(keycode) = keymap.keycode_for_vk(vk) else {
        return false;
    };
    let mask = hotkey_mods_to_x11_mask(mods);
    let mut grabbed: Vec<u16> = Vec::new();
    for variant in HOTKEY_MASK_VARIANTS {
        let m = mask | variant;
        let ok = conn
            .grab_key(
                false,
                root,
                ModMask::from(m),
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map(|c| c.check().is_ok())
            .unwrap_or(false);
        if !ok {
            // Another client owns (a variant of) this chord —
            // roll back our partial grabs and report failure.
            for m in grabbed {
                let _ = conn.ungrab_key(keycode, root, ModMask::from(m));
            }
            let _ = conn.flush();
            return false;
        }
        grabbed.push(m);
    }
    entries.push(HotkeyEntry {
        vk,
        mods,
        keycode,
        mask,
        callback,
    });
    true
}

fn ungrab_hotkey(conn: &RustConnection, root: u32, entry: &HotkeyEntry) {
    use x11rb::protocol::xproto::ModMask;
    for variant in HOTKEY_MASK_VARIANTS {
        let _ = conn.ungrab_key(entry.keycode, root, ModMask::from(entry.mask | variant));
    }
    let _ = conn.flush();
}

// ---- block_input (Win32 BlockInput equivalent) ----
//
// A core `XGrabKeyboard`+`XGrabPointer` would also swallow the
// macro's own XTEST injection (enigo), because core grabs redirect
// the MASTER devices and XTEST slaves feed the masters — the macro
// would block itself, unlike Win32 `BlockInput`, which blocks
// physical input while `SendInput` still lands. XInput2 grabs are
// per-device, so grabbing only the PHYSICAL slave devices (every
// enabled slave/floating slave except the "Virtual core XTEST *"
// pair) blocks the user's keyboard/mouse/touch while our injected
// events flow to the focused window untouched.
//
// The grabs live on a dedicated thread's connection: release is an
// explicit ungrab + thread exit, and ANY failure path (thread
// panic, host drop, process death, X connection loss) releases the
// grabs server-side when the connection closes — input can never be
// left stuck blocked by a dead client. The thread drains (and
// discards) the grabbed devices' events so a user mashing keys
// during a long macro cannot fill the server's per-client buffer,
// and re-grabs on XI hierarchy changes so a device plugged in
// mid-playback is blocked too.
//
// Honest limits (internal notes B1/BJ1): XWayland clients only on a
// Wayland session (native Wayland input is not ours to block);
// physical hotkey chords are swallowed with everything else, as
// under Win32 BlockInput; the pointer sprite may still move with
// the physical mouse (events are discarded, the master pointer is
// not frozen), so PauseOnMouse can still observe motion.

/// XI device types that carry physical input: slave pointer (3),
/// slave keyboard (4), floating slave (5). Masters (1/2) are never
/// grabbed — they aggregate the XTEST slaves our injection uses.
fn blockable_device(device_type: u16, enabled: bool, name: &[u8]) -> bool {
    if !enabled || !matches!(device_type, 3..=5) {
        return false;
    }
    // The XTEST slaves are the synthetic-input path (enigo); every
    // X server names them "Virtual core XTEST pointer/keyboard".
    !name.windows(5).any(|w| w.eq_ignore_ascii_case(b"xtest"))
}

/// XI event mask for the device grabs: every input event class a
/// grabbed device can produce is reported to (and discarded by)
/// the grab thread instead of reaching applications.
fn block_grab_mask() -> u32 {
    use x11rb::protocol::xinput::XIEventMask;
    u32::from(
        XIEventMask::KEY_PRESS
            | XIEventMask::KEY_RELEASE
            | XIEventMask::BUTTON_PRESS
            | XIEventMask::BUTTON_RELEASE
            | XIEventMask::MOTION
            | XIEventMask::TOUCH_BEGIN
            | XIEventMask::TOUCH_UPDATE
            | XIEventMask::TOUCH_END,
    )
}

const BLOCK_INPUT_REGRAB_WARNING: &str =
    "openrecorder: warning: Linux block_input could not grab a \
     newly attached X11 input device — it stays unblocked";

const BLOCK_INPUT_GRAB_LOST_WARNING: &str = "openrecorder: warning: Linux block_input grab ended \
     unexpectedly — physical input is no longer blocked";

/// Warn once per failure KIND: the block-input warnings used to
/// share one `Once`, so an initial-grab failure suppressed the
/// hotplug re-grab warning (and vice versa) for the process. The
/// re-grab failure and a grab lost mid-playback also queue for
/// the GUI via the pending stash — the grab thread has no host,
/// and playback otherwise continues believing input is blocked.
/// The initial failures stay stderr here: playback already queues
/// the generic block-input-unavailable GUI warning for them, and
/// `note_block_input_failure` covers the re-grab-after-success
/// case where that generic warning was already spent.
/// Latched block-input warning identities, as the gate's
/// `(kind, kind+message)` hash pairs — retaining
/// `kind\0msg` verbatim kept unbounded text per identity
/// with no count cap, the shape the pending stash caps
/// exist to prevent. Past [`MAX_TRACKED_BLOCK_WARNINGS`] a
/// new warning still claims (logs) but is not retained, so
/// its repeat logs again: the gate's tracking-cap rule.
static WARNED_BLOCK_WARNINGS: Mutex<Option<BlockWarningLatch>> = Mutex::new(None);

type BlockWarningLatch = std::collections::HashSet<((u64, u64), (u64, u64))>;

/// Most block-input warning identities latched; mirrors the
/// host gate's tracking cap. The current kinds are five
/// static strings, so this only bounds a future dynamic one.
const MAX_TRACKED_BLOCK_WARNINGS: usize = 512;

fn warn_block_once(kind: &str, msg: &str) {
    warn_block_once_into(&WARNED_BLOCK_WARNINGS, &PENDING_BACKEND_WARNINGS, kind, msg);
}

/// Re-arm a block-input warning kind after the grab recovered:
/// clear the process latch and queue the host-gate re-arm, so a
/// later failure warns again instead of staying silent for the
/// process's lifetime. Consecutive failures still warn once.
fn forget_block_warning(kind: &str) {
    forget_block_warning_into(&WARNED_BLOCK_WARNINGS, kind);
    forget_pending_warning_key(kind);
}

fn forget_block_warning_into(warned: &Mutex<Option<BlockWarningLatch>>, kind: &str) {
    if let Some(set) = warned.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let kind = warning_identity(kind, "");
        set.retain(|(latched_kind, _)| *latched_kind != kind);
    }
}

/// [`warn_block_once`] over explicit slots so the warn-once +
/// pending-stash behaviour is testable without the process-wide
/// statics. Returns whether this call claimed `kind`.
fn warn_block_once_into(
    warned: &Mutex<Option<BlockWarningLatch>>,
    pending: &Mutex<PendingWarningStash>,
    kind: &str,
    msg: &str,
) -> bool {
    let claimed = {
        let mut warned = warned.lock().unwrap_or_else(|e| e.into_inner());
        let set = warned.get_or_insert_with(Default::default);
        let identity = (warning_identity(kind, ""), warning_identity(kind, msg));
        if set.contains(&identity) {
            false
        } else {
            if set.len() < MAX_TRACKED_BLOCK_WARNINGS {
                set.insert(identity);
            }
            true
        }
    };
    if claimed {
        crate::err_line!("{}", bounded_warning_line(msg));
        if matches!(
            kind,
            "block-input-regrab" | "block-input-hotplug-watch" | "block-input-grab-lost"
        ) {
            stash_pending_into(pending, kind, msg);
        }
    }
    claimed
}

/// XI hierarchy flags that revoke an existing device grab
/// server-side: `SLAVE_REMOVED` (1<<3) and `DEVICE_DISABLED`
/// (1<<7). Attach/detach keep the grab (the device stays a
/// blockable slave/floating slave either way).
fn hierarchy_revokes_grab(flags: u32) -> bool {
    flags & ((1 << 3) | (1 << 7)) != 0
}

/// Drop `grabbed` ids that are no longer present-and-blockable.
/// A removed/disabled device's grab is gone server-side, but the
/// id used to stay in `grabbed` forever — so if the server later
/// re-enabled it or reused the id for a newly attached device,
/// the re-grab skipped it as "already grabbed" and it stayed
/// unblocked while playback believed it blocked.
fn prune_grabbed(grabbed: &mut Vec<u16>, present_blockable: &[u16]) {
    grabbed.retain(|id| present_blockable.contains(id));
}

/// Grab every currently-present blockable device not already in
/// `grabbed`. On the initial grab (`initial`) any failure rolls
/// back everything and returns `false` — partial blocking reported
/// as success would be a silent pretend-block. On a hotplug
/// re-grab, failures only warn (the devices already blocked stay
/// blocked). Zero blockable devices is a failure either way at
/// start: there is nothing physical we can block (e.g. a nested
/// server whose input arrives through the masters only).
fn grab_blockable_devices(
    conn: &RustConnection,
    root: u32,
    grabbed: &mut Vec<u16>,
    initial: bool,
) -> bool {
    use x11rb::protocol::xinput::{ConnectionExt as _, GrabOwner};
    use x11rb::protocol::xproto::{GrabMode, GrabStatus};

    let devices = match conn
        .xinput_xi_query_device(0u16) // XIAllDevices
        .ok()
        .and_then(|c| c.reply().ok())
    {
        Some(r) => r.infos,
        None => {
            // A failed device query on a hotplug re-grab is the
            // same degradation as a refused grab — the newly
            // attached device stays unblocked — but it used to
            // return silently, so playback believed every device
            // was blocked. Warn once like the grab-failure arm.
            // The initial query stays stderr-free here: playback
            // already queues the generic block-input-unavailable
            // GUI warning when the initial grab fails.
            if !initial {
                warn_block_once("block-input-regrab", BLOCK_INPUT_REGRAB_WARNING);
            }
            return false;
        }
    };
    let present_blockable: Vec<u16> = devices
        .iter()
        .filter(|d| blockable_device(u16::from(d.type_), d.enabled, &d.name))
        .map(|d| d.deviceid)
        .collect();
    prune_grabbed(grabbed, &present_blockable);
    let targets: Vec<u16> = present_blockable
        .into_iter()
        .filter(|id| !grabbed.contains(id))
        .collect();
    if initial && targets.is_empty() {
        warn_block_once(
            "block-input-no-devices",
            "openrecorder: warning: Linux block_input found no physical X11 \
             input devices to block — BlockInputOnPlayback will be a no-op",
        );
        return false;
    }
    let mask = [block_grab_mask()];
    let mut newly: Vec<u16> = Vec::new();
    let mut regrab_failed = false;
    for id in targets {
        let status = conn
            .xinput_xi_grab_device(
                root,
                x11rb::CURRENT_TIME,
                0u32, // no cursor change
                id,
                GrabMode::ASYNC,
                GrabMode::ASYNC, // paired master stays live (XTEST)
                GrabOwner::from(false),
                &mask,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.status);
        if status == Some(GrabStatus::SUCCESS) {
            newly.push(id);
        } else if initial {
            for done in newly {
                let _ = conn.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, done);
            }
            let _ = conn.flush();
            warn_block_once(
                "block-input-grab-failed",
                "openrecorder: warning: Linux block_input could not grab every \
                 physical X11 input device (another client may hold a grab) — \
                 BlockInputOnPlayback will be a no-op",
            );
            return false;
        } else {
            regrab_failed = true;
            warn_block_once("block-input-regrab", BLOCK_INPUT_REGRAB_WARNING);
        }
    }
    grabbed.extend(newly);
    if !initial && !regrab_failed {
        // Every present device is grabbed again: a later
        // re-grab failure warns afresh.
        forget_block_warning("block-input-regrab");
    }
    true
}

struct BlockClient {
    tx: std::sync::mpsc::Sender<std::sync::mpsc::Sender<bool>>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// What `block_input(true)` does with the current slot. A client
/// whose grab thread already exited (X connection loss, panic)
/// holds no grabs — the server released them with the
/// connection — so reporting "already blocked" would be a
/// pretend-block; it must spawn a fresh grab instead.
#[derive(Debug, PartialEq, Eq)]
enum BlockTrueAction {
    AlreadyBlocked,
    Spawn,
}

fn block_true_action(has_client: bool, thread_alive: bool) -> BlockTrueAction {
    if has_client && thread_alive {
        BlockTrueAction::AlreadyBlocked
    } else {
        BlockTrueAction::Spawn
    }
}

/// How long cleanup waits for the grab thread to actually exit
/// before detaching it. Normal teardown after a confirmed reply
/// is microseconds; the grace only bounds the pathological case.
const BLOCK_JOIN_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

/// Join `join` if it finishes within `grace`, otherwise detach it
/// (dropping the handle) and return. Callers must already have
/// their confirmation — a flushed ungrab reply, a dead thread, or
/// an abandoned spawn whose request channel is closed — so
/// detaching never fabricates a result: it only stops a wedged
/// teardown (or a spawn stuck in a blocking X reply) from hanging
/// playback cleanup / `block_input(true)` without bound. A
/// detached grab thread still owns its connection, so its grabs
/// release when it eventually exits or the process dies; an
/// abandoned spawn that finishes setup sees the closed request
/// channel and exits the same way.
fn join_bounded(join: std::thread::JoinHandle<()>, grace: std::time::Duration) {
    let deadline = std::time::Instant::now() + grace;
    while !join.is_finished() {
        let now = std::time::Instant::now();
        if now >= deadline {
            return; // detach
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(5)));
    }
    let _ = join.join();
}

impl BlockClient {
    fn is_alive(&self) -> bool {
        self.join.as_ref().is_some_and(|j| !j.is_finished())
    }

    /// Connect + grab synchronously (bounded wait); `None` when
    /// input could not be blocked, with nothing left grabbed.
    fn spawn() -> Option<Self> {
        if display_unavailable("input blocking (BlockInputOnPlayback)") {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
        let join = std::thread::Builder::new()
            .name("LinuxBlockInput".into())
            .spawn(move || block_loop(rx, ready_tx))
            .ok()?;
        match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(true) => Some(Self {
                tx,
                join: Some(join),
            }),
            _ => {
                // Abandon, bounded: setup can wedge indefinitely
                // in a blocking X reply (hung server), and an
                // unbounded join here would defeat the 5s timeout
                // and hang `block_input(true)` forever. Closing
                // the request channel makes a setup that does
                // finish exit at once, releasing any grabs with
                // its connection.
                drop(tx);
                join_bounded(join, BLOCK_JOIN_GRACE);
                None
            }
        }
    }

    /// Ungrab everything and stop the thread. `true` once input
    /// is confirmed unblocked — including when the
    /// thread/connection already died, since the server releases
    /// grabs with the connection. `false` keeps `self` usable:
    /// the caller retains the client in its slot so a later
    /// `block_input(false)` retries instead of reporting a
    /// spurious success while the grab thread may still hold
    /// every device (the slot used to be emptied before the
    /// attempt, so the retry found nothing and claimed success).
    /// A retry queues a second request behind the first; the
    /// thread ungrabs on the first, exits, and the join-finished
    /// check below confirms the release even though the second
    /// request is never answered.
    fn release(&mut self) -> bool {
        self.release_with_timeout(std::time::Duration::from_secs(5))
    }

    fn release_with_timeout(&mut self, timeout: std::time::Duration) -> bool {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        // A failed send means the request channel is closed: the
        // thread is gone or exiting, which closes the connection
        // and releases the grabs server-side — confirmed by the
        // join check below, not assumed.
        let _ = self.tx.send(reply_tx);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match reply_rx.try_recv() {
                Ok(true) => break,
                // Ungrab flush failed: the thread still exits and
                // drops the connection, releasing the grabs
                // server-side — fall through to the join check
                // instead of reporting a stuck block.
                Ok(false) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if !self.is_alive() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Confirmed unblocked: either the ungrab flush replied
        // `true` or the thread (and its connection) is already
        // gone. Only teardown remains, so join with a bounded
        // grace and detach a wedged teardown instead of hanging
        // cleanup without bound — detaching cannot resurrect the
        // grabs, which the flushed ungrab / closed connection
        // already released.
        if let Some(join) = self.join.take() {
            join_bounded(join, BLOCK_JOIN_GRACE);
        }
        true
    }
}

fn block_loop(
    rx: std::sync::mpsc::Receiver<std::sync::mpsc::Sender<bool>>,
    ready_tx: std::sync::mpsc::Sender<bool>,
) {
    use x11rb::protocol::xinput::{ConnectionExt as _, EventMask as XiMask, XIEventMask};

    let setup = (|| -> Option<(RustConnection, u32, Vec<u16>)> {
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen_num].root;
        let ver = conn.xinput_xi_query_version(2, 0).ok()?.reply().ok()?;
        if ver.major_version < 2 {
            return None;
        }
        // Hotplug notifications (best-effort: without them devices
        // present at block time are still blocked, but a device
        // plugged in mid-playback is never re-grabbed — warn once
        // below, after the initial grab succeeds, instead of
        // leaving that degradation silent).
        let hotplug_watched = conn
            .xinput_xi_select_events(
                root,
                &[XiMask {
                    deviceid: 0, // XIAllDevices
                    mask: vec![XIEventMask::HIERARCHY],
                }],
            )
            .map(|c| c.check().is_ok())
            .unwrap_or(false);
        let mut grabbed = Vec::new();
        if !grab_blockable_devices(&conn, root, &mut grabbed, true) {
            return None;
        }
        if hotplug_watched {
            forget_block_warning("block-input-hotplug-watch");
        } else {
            warn_block_once(
                "block-input-hotplug-watch",
                "openrecorder: warning: Linux block_input could not watch \
                 for newly attached X11 input devices — a device plugged \
                 in during playback stays unblocked",
            );
        }
        Some((conn, root, grabbed))
    })();
    let Some((conn, root, grabbed)) = setup else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = ready_tx.send(true);

    // From here the grabs are live and playback believes input
    // is blocked. An unexpected thread exit releases them
    // server-side (connection close) but used to be silent, so
    // the user kept believing input was blocked. Surface it
    // warn-once; a deliberate release stays silent.
    let exit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        block_loop_run(conn, root, grabbed, rx)
    }));
    let warns = match exit {
        Ok(exit) => block_exit_warns_grab_lost(exit),
        Err(_) => true, // panicked mid-playback; grabs released
    };
    if warns {
        warn_block_once("block-input-grab-lost", BLOCK_INPUT_GRAB_LOST_WARNING);
    }
}

/// How the grab thread's live phase ended.
#[derive(Debug, PartialEq, Eq)]
enum BlockLoopExit {
    /// `release()` asked for the ungrab (pause/stop/finish/drop).
    Released,
    /// The request channel closed without a release request.
    /// Only reachable deliberately: spawn-timeout abandonment
    /// (playback already gets the generic unavailable warning)
    /// or the detached thread after a release timeout. Either
    /// way unblocking was requested, so no warning.
    HostGone,
    /// The X connection died mid-playback; the server released
    /// every grab while playback still believes input blocked.
    ConnectionLost,
}

fn block_exit_warns_grab_lost(exit: BlockLoopExit) -> bool {
    exit == BlockLoopExit::ConnectionLost
}

fn block_loop_run(
    conn: RustConnection,
    root: u32,
    mut grabbed: Vec<u16>,
    rx: std::sync::mpsc::Receiver<std::sync::mpsc::Sender<bool>>,
) -> BlockLoopExit {
    use x11rb::protocol::xinput::ConnectionExt as _;
    use x11rb::protocol::Event;

    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(5)) {
            Ok(reply) => {
                for id in grabbed.drain(..) {
                    let _ = conn.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, id);
                }
                let ok = conn.flush().is_ok();
                let _ = reply.send(ok);
                return BlockLoopExit::Released;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // Dropping the connection releases the grabs
                // server-side.
                return BlockLoopExit::HostGone;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Drain + discard grabbed-device events; re-grab on hotplug.
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::XinputHierarchy(ev))) => {
                    // A removed/disabled device's grab is revoked
                    // server-side; forget the id first so a
                    // same-id device that is already back (disable
                    // + re-enable coalesced before this query) is
                    // re-grabbed instead of skipped as held.
                    for info in &ev.infos {
                        if hierarchy_revokes_grab(u32::from(info.flags)) {
                            grabbed.retain(|id| *id != info.deviceid);
                        }
                    }
                    grab_blockable_devices(&conn, root, &mut grabbed, false);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return BlockLoopExit::ConnectionLost,
            }
        }
    }
}

impl Drop for LinuxHost {
    fn drop(&mut self) {
        // Never leave physical input blocked past the host's life.
        let client = self
            .block
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut client) = client {
            // Final attempt; the result cannot be retried past
            // the host's life. Even on failure the client (and
            // its request sender) drops here, so the grab thread
            // exits and the server releases the grabs with its
            // connection.
            client.release();
        }
    }
}

/// RAII guard for `watch_any_input` on Linux; dropping stops the
/// capture thread.
struct LinuxInputWatch {
    recorder: LinuxInputRecorder,
}

impl Drop for LinuxInputWatch {
    fn drop(&mut self) {
        self.recorder.stop();
    }
}

impl LinuxHost {
    fn window_exists_warned(
        &self,
        title: &str,
        treat_as_regex: bool,
        warn: crate::dotnet_regex::RegexWarningSink<'_>,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        // Windows `WindowExists` semantics exactly: match against
        // the titles list, invalid regex = false on a clean
        // enumeration (never a panic on this path, unlike
        // close/switch/move). A match collected before
        // enumeration failed partway still counts with a
        // warn-once naming the caption; no match plus a failure
        // is the lookup throw naming it (the edit-dialog Test
        // variant catches that panic as could-not-determine),
        // never a silent not-found. A clean enumeration re-arms
        // the warning on both surfaces, including a clean Test
        // scan re-arming the GUI gate.
        let Some((titles, failure)) = self
            .with_x11(|x| {
                x.window_ops_available().then(|| {
                    let (windows, failure) = x.list_windows_checked();
                    (
                        windows.into_iter().map(|(_, t)| t).collect::<Vec<_>>(),
                        failure,
                    )
                })
            })
            .flatten()
        else {
            self.warn_window_lookup_unavailable(is_stopped);
            return false;
        };
        let matched = crate::command::window_exists_in_titles_warned(
            titles.iter().map(String::as_str),
            title,
            treat_as_regex,
            warn,
        );
        linux_window_exists_from_enumeration(
            matched,
            failure,
            title,
            warn,
            Some(&|_| self.rearm_window_enumeration_warnings()),
            is_stopped,
        )
    }
}

impl PlatformHost for LinuxHost {
    fn queue_backend_warning(&self, key: &str, msg: String) {
        self.warn_backend(key, msg);
    }
    fn forget_backend_warning(&self, key: &str, msg: &str) {
        // Bounded forms, matching `claim_warning`: a re-arm
        // naming the raw overlong key/message clears the
        // folded claim a pending drain made.
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(
                &bounded_pending_warning_key(key),
                &bounded_pending_warning_message(msg),
            );
    }
    fn forget_backend_warning_key(&self, key: &str) {
        self.forget_warning_keys(&[key]);
    }
    fn take_backend_warnings(&self) -> Vec<String> {
        // Async portal verdicts land in client status, not in a
        // call result: GlobalShortcuts bind denial (registration
        // queued optimistically) and a PipeWire stream dying
        // mid-session (revoke/unplug). Poll them here — the GUI
        // tick drains this — and fold into the same warn-once
        // queue instead of leaving them stderr-only.
        let hotkey_error = self
            .portal_hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|c| c.status().last_error);
        if hotkey_error.is_none() {
            self.forget_warning_keys(&["portal-hotkeys"]);
        }
        if let Some(e) = hotkey_error {
            self.warn_backend(
                "portal-hotkeys",
                format!(
                    "Wayland global hotkeys unavailable ({e}) — hotkeys \
                     will not fire; enable XWayland or use an X11 \
                     session for full function"
                ),
            );
        }
        if let Some(status) = self.portal_screen_capture_status() {
            if status.state != PortalScreenCaptureState::Dead {
                self.forget_warning_keys(&["portal-capture-dead"]);
            }
            if status.state == PortalScreenCaptureState::Dead {
                let detail = status
                    .last_error
                    .unwrap_or_else(|| "stream disconnected".to_string());
                self.warn_backend(
                    "portal-capture-dead",
                    format!(
                        "Wayland portal screen capture stopped ({detail}) — \
                         FIND/IF PIXEL/IMAGE will not match"
                    ),
                );
            }
        }
        self.drain_pending_backend_warnings(&PENDING_BACKEND_WARNINGS);
        std::mem::take(
            &mut *self
                .backend_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }
    // ---- cursor / mouse ----
    fn mouse_buttons_swapped(&self) -> bool {
        // X11 left-handed users swap buttons 1<->3 in the server
        // pointer mapping. Injection goes through that mapping
        // (XTest button 1 is delivered as logical 3), while XInput2
        // raw recording reports the physical button — so without
        // reporting the swap here, a `Click` command right-clicks
        // and recording stores the primary button as
        // `RightButtonDown`. Queried live per call, like
        // `GetSystemMetrics(SM_SWAPBUTTON)` on Windows, so toggling
        // the setting mid-session is picked up. The portal path
        // injects evdev codes through the compositor, whose
        // left-handed handling applies to physical devices; whether
        // it also remaps virtual ones is compositor-specific, so
        // report unswapped there rather than double-swap.
        if portal_enabled() {
            return false;
        }
        self.with_x11(|x| {
            x.conn
                .get_pointer_mapping()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| pointer_mapping_swapped(&r.map))
        })
        .unwrap_or(false)
    }
    fn set_cursor_pos(&self, x: i32, y: i32) {
        self.stamp_injected();
        if portal_enabled() {
            // No pointer granted (a keyboard-only session):
            // the move cannot land and there is no checked
            // result to report it through, so queue the
            // partial-grant warning instead of silently
            // leaving the cursor where it was.
            let mut partial = None;
            self.with_portal(|p| {
                if p.has_pointer() {
                    p.pointer_move_absolute(x, y)
                } else {
                    partial = portal_partial_grant_warning(p.has_keyboard(), p.has_pointer());
                    Ok(())
                }
            });
            self.warn_portal_partial_grant(partial);
            return;
        }
        // enigo's X11 transport rejects coordinates outside i16
        // (XTestFakeInput root_x/root_y are i16) and the error was
        // swallowed, leaving the cursor in place for a following
        // Click to hit the wrong spot. Clamp into range so an
        // off-screen target (macro recorded on a left-of-primary
        // Windows/macOS monitor, huge relative offset) lands on the
        // nearest edge — the X server clamps to the screen, matching
        // the portal path's stream clamp.
        let x = x.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let y = y.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        self.with_enigo(|e| {
            let _ = e.move_mouse(x, y, Coordinate::Abs);
        });
    }
    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        if portal_enabled() {
            // The portal has no cursor query; report the last
            // position we injected (None until the first move, and
            // never establish a session just to answer this).
            return self.portal_if_established(|p| p.last_pos()).flatten();
        }
        // Not enigo's `location()`: it returns the query's
        // root_x/root_y unchecked, which are the other
        // screen's coordinates when the pointer is not on this
        // screen (see `pointer_position`). Query on the capture
        // connection and withhold the position instead, warning
        // once per episode and re-arming on a same-screen read
        // (including a not-yet-drained recording warning for
        // the same kind, so a recurrence warns afresh).
        let queried = self.with_x11(|x| {
            let root = x.root()?;
            let r = x.conn.query_pointer(root).ok()?.reply().ok()?;
            Some(pointer_position(r.same_screen, r.root_x, r.root_y))
        });
        match queried {
            Some(Some(Some(pos))) => {
                self.forget_warning_keys(&[POINTER_OTHER_SCREEN_KEY]);
                forget_pending_warning_key(POINTER_OTHER_SCREEN_KEY);
                Some(pos)
            }
            Some(Some(None)) => {
                self.warn_backend(
                    POINTER_OTHER_SCREEN_KEY,
                    POINTER_OTHER_SCREEN_MSG.to_string(),
                );
                None
            }
            // No usable display / query failed: the connect
            // warning (if any) already covers it.
            _ => None,
        }
    }
    fn send_mouse_button(&self, code: MouseEventCodes, delta: i32) {
        let _ = self.send_mouse_button_checked(code, delta);
    }
    fn send_mouse_button_checked(&self, code: MouseEventCodes, delta: i32) -> bool {
        self.stamp_injected();
        match code {
            MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel => {
                let vertical = code == MouseEventCodes::Wheel;
                let clicks = {
                    let mut res = self
                        .wheel_residual
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let slot = if vertical { &mut res.0 } else { &mut res.1 };
                    let (clicks, rem) = wheel_clicks(*slot, delta);
                    *slot = rem;
                    clicks
                };
                if clicks == 0 {
                    return true;
                }
                // Windows: positive vertical delta = wheel up/away;
                // enigo: positive = scroll down. Horizontal agrees
                // (positive = right) on both.
                if portal_enabled() {
                    // Portal discrete steps: positive = down/right.
                    // Windows vertical delta positive = up, horizontal
                    // positive = right.
                    let steps = if vertical { -clicks } else { clicks };
                    let axis = if vertical { 0 } else { 1 };
                    // No pointer granted (a keyboard-only
                    // session, which connect accepts): the step
                    // cannot land, so report it not-landed and
                    // queue the partial-grant warning instead of
                    // vacuous success — the plain MOUSE path
                    // discards this result. A lost/unavailable
                    // session is likewise not-landed.
                    let mut partial = None;
                    let landed = self
                        .with_portal(|p| {
                            if !portal_mouse_event_can_land(p.has_pointer(), code) {
                                partial =
                                    portal_partial_grant_warning(p.has_keyboard(), p.has_pointer());
                                return Ok(false);
                            }
                            p.pointer_axis_discrete(axis, steps).map(|()| true)
                        })
                        .unwrap_or(false);
                    self.warn_portal_partial_grant(partial);
                    return landed;
                }
                let (length, axis) = if vertical {
                    (-clicks, Axis::Vertical)
                } else {
                    (clicks, Axis::Horizontal)
                };
                self.with_enigo(|e| e.scroll(length, axis).is_ok()) == Some(true)
            }
            MouseEventCodes::Move | MouseEventCodes::Other(_) => true,
            _ => {
                let (button, direction) = match code {
                    MouseEventCodes::LeftButtonDown => (Button::Left, Direction::Press),
                    MouseEventCodes::LeftButtonUp => (Button::Left, Direction::Release),
                    MouseEventCodes::RightButtonDown => (Button::Right, Direction::Press),
                    MouseEventCodes::RightButtonUp => (Button::Right, Direction::Release),
                    MouseEventCodes::MiddleButtonDown => (Button::Middle, Direction::Press),
                    MouseEventCodes::MiddleButtonUp => (Button::Middle, Direction::Release),
                    MouseEventCodes::Click => (Button::Left, Direction::Click),
                    MouseEventCodes::RightClick => (Button::Right, Direction::Click),
                    _ => unreachable!("wheel/move/other handled above"),
                };
                if portal_enabled() {
                    let btn = match button {
                        Button::Left => BTN_LEFT,
                        Button::Right => BTN_RIGHT,
                        Button::Middle => BTN_MIDDLE,
                        _ => return true,
                    };
                    // No pointer granted: a press/click cannot
                    // land, so report it not-landed and queue
                    // the partial-grant warning instead of
                    // vacuous success (the plain MOUSE path
                    // discards this result). A release stays
                    // vacuous: nothing could be held through
                    // this route, so cleanup has no retry. A
                    // lost/unavailable session is likewise
                    // not-landed.
                    let mut partial = None;
                    let landed = self
                        .with_portal(|p| {
                            if !portal_mouse_event_can_land(p.has_pointer(), code) {
                                partial =
                                    portal_partial_grant_warning(p.has_keyboard(), p.has_pointer());
                                return Ok(false);
                            }
                            if !p.has_pointer() {
                                return Ok(true);
                            }
                            match direction {
                                Direction::Press => p.pointer_button(btn, true),
                                Direction::Release => p.pointer_button(btn, false),
                                Direction::Click => {
                                    p.pointer_button(btn, true)?;
                                    p.pointer_button(btn, false)
                                }
                            }
                            .map(|()| true)
                        })
                        .unwrap_or(false);
                    self.warn_portal_partial_grant(partial);
                    return landed;
                }
                self.with_enigo(|e| e.button(button, direction).is_ok()) == Some(true)
            }
        }
    }

    // ---- keyboard ----
    fn send_key(&self, vk: i32, event: KeyboardEventType) {
        let _ = self.send_key_checked(vk, event);
    }
    // No distinct keybd path here: it routes through `send_key`,
    // so the checked variant routes through `send_key_checked`.
    fn send_keybd_event_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
        self.send_key_checked(vk, event)
    }
    fn send_key_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
        if portal_enabled() {
            // Unmapped VK: its press could not have landed either
            // — vacuous success, nothing for cleanup to retry.
            let Some(keysym) = vk_to_keysym(vk) else {
                return true;
            };
            self.stamp_injected();
            // No keyboard granted (a pointer-only session, which
            // connect accepts): a press cannot land, so report
            // it not-landed instead of vacuous success — the
            // paste chord relies on that to warn that TYPE TEXT
            // pasted nothing instead of carrying on silently.
            // A release stays vacuous: nothing could be held
            // through this route, so cleanup has no retry. A
            // lost/unavailable session is likewise not-landed.
            // The partial-grant warning queues alongside the
            // not-landed result: the paste chord surfaces its
            // own warning from that result, but a plain
            // Keyboard command discards it, so without this
            // its press is still a silent no-op.
            let mut partial = None;
            let landed = self
                .with_portal(|p| {
                    if !portal_key_event_can_land(p.has_keyboard(), event) {
                        partial = portal_partial_grant_warning(p.has_keyboard(), p.has_pointer());
                        return Ok(false);
                    }
                    if !p.has_keyboard() {
                        return Ok(true);
                    }
                    match event {
                        KeyboardEventType::KeyDown => p.key_keysym(keysym, true),
                        KeyboardEventType::KeyUp => p.key_keysym(keysym, false),
                        KeyboardEventType::KeyPress => {
                            p.key_keysym(keysym, true)?;
                            p.key_keysym(keysym, false)
                        }
                    }
                    .map(|()| true)
                })
                .unwrap_or(false);
            self.warn_portal_partial_grant(partial);
            return landed;
        }
        let Some(key) = vk_to_key(vk) else {
            return true;
        };
        // VK_RMENU must go out as the keysym this layout's right-Alt
        // key actually carries (AltGr vs Alt_R — see `rmenu_keysym`),
        // resolved against the live keymap on press and paired on
        // release so a mid-chord layout switch cannot stick a key.
        let key = if vk == 0xA5 {
            let mut down = self
                .rmenu_down_keysym
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let ks = match event {
                KeyboardEventType::KeyUp => down.take().unwrap_or_else(resolve_rmenu_keysym),
                KeyboardEventType::KeyDown => {
                    let ks = resolve_rmenu_keysym();
                    *down = Some(ks);
                    ks
                }
                KeyboardEventType::KeyPress => resolve_rmenu_keysym(),
            };
            Key::Other(ks)
        } else {
            key
        };
        self.stamp_injected();
        let direction = match event {
            KeyboardEventType::KeyDown => Direction::Press,
            KeyboardEventType::KeyUp => Direction::Release,
            KeyboardEventType::KeyPress => Direction::Click,
        };
        self.with_enigo(|e| e.key(key, direction).is_ok()) == Some(true)
    }

    fn try_register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        if portal_enabled() {
            // Wayland-native: XGrabKey cannot work, so chords go
            // through the GlobalShortcuts portal. Registration is
            // queued asynchronously there (consent dialog); the
            // manager logs the compositor's actual verdict instead
            // of this call pretending to know it.
            let mut slot = self
                .portal_hotkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = PortalHotkeyClient::spawn();
            }
            return match slot.as_ref() {
                Some(client) => client.register(vk, mods, on_press),
                None => false,
            };
        }
        let mut slot = self.hotkeys.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            // Failure is not cached (see the field doc), matching
            // the portal-hotkeys path above: a registration made
            // before the X server was ready must not strand every
            // later registration.
            *slot = HotkeyClient::spawn().map(Some);
        }
        match slot.as_ref().and_then(|o| o.as_ref()) {
            Some(client) => client.register(vk, mods, on_press),
            None => false,
        }
    }
    fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
        // Route to whichever client exists (the env gate cannot
        // flip mid-process in practice, but a chord must never be
        // stranded on the other path).
        if let Some(client) = self
            .portal_hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            client.unregister(vk, mods);
        }
        let slot = self.hotkeys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = slot.as_ref().and_then(|o| o.as_ref()) {
            let _ = client.tx.send(HotkeyOp::Unregister { vk, mods });
        }
    }
    fn unregister_hotkeys(&self) {
        if let Some(client) = self
            .portal_hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            client.unregister_all();
        }
        let slot = self.hotkeys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = slot.as_ref().and_then(|o| o.as_ref()) {
            let _ = client.tx.send(HotkeyOp::UnregisterAll);
        }
    }
    fn watch_any_input(&self, on_input: Box<dyn FnMut() + Send>) -> Option<Box<dyn InputWatch>> {
        // First captured event (key, button, wheel or motion — the
        // Windows LL-hook watch fires on all of them) wins, once.
        let cb = Mutex::new(Some(on_input));
        let mut recorder = LinuxInputRecorder::new();
        recorder.set_event_handler(move |_ev, _event_ms| {
            if let Some(mut f) = cb.lock().unwrap_or_else(|e| e.into_inner()).take() {
                f();
            }
        });
        // X11 only: see `LinuxInputRecorder::start_x11` — the
        // InputCapture portal's barrier-triggered, input-diverting
        // capture must not hijack a wait-for-user.
        if recorder.start_x11() {
            self.forget_warning_keys(&["wait-for-user-watch"]);
            Some(Box::new(LinuxInputWatch { recorder }))
        } else {
            // The only production caller is WAIT FOR USER any-input:
            // with no watch and timeout 0 the wait hangs until stop
            // while the strip just says "Waiting for user..." — queue
            // a GUI warning (once per kind), not only the command's
            // stderr line, so the user learns why input never resumes
            // it and that hotkey mode / a timeout still work.
            self.warn_backend(
                "wait-for-user-watch",
                "WAIT FOR USER (wait for any activity) cannot watch for \
                 input in this session (Wayland-native/headless) — the \
                 wait can only end via its timeout or playback stop; \
                 use the hotkey mode or set a timeout, or use an X11 \
                 session"
                    .to_string(),
            );
            None
        }
    }
    /// Win32 `BlockInput` equivalent via XInput2 per-device grabs
    /// of the physical slaves (see the block-input section above):
    /// physical keyboard/mouse/touch is discarded while our own
    /// XTEST injection still lands, exactly the specified playback
    /// contract. Idempotent both ways — `true` while already
    /// blocked and `false` while not blocked are no-op successes,
    /// matching the unconditional C# call sites (start/resume pass
    /// the setting, pause/stop/finish pass `false`). `false` is
    /// returned honestly when blocking is impossible (no DISPLAY,
    /// no XInput2, no physical devices, a grab already held).
    fn block_input(&self, block: bool) -> bool {
        let mut slot = self.block.lock().unwrap_or_else(|e| e.into_inner());
        if block {
            let alive = slot.as_ref().is_some_and(|c| c.is_alive());
            if block_true_action(slot.is_some(), alive) == BlockTrueAction::AlreadyBlocked {
                self.note_block_input_success();
                return true;
            }
            // A dead client's thread already exited, so dropping
            // it cannot block; its grabs died with its connection.
            *slot = None;
            match BlockClient::spawn() {
                Some(client) => {
                    *slot = Some(client);
                    self.note_block_input_success();
                    true
                }
                None => {
                    // Covers every spawn failure arm (no DISPLAY,
                    // connect/XInput2 failure, initial grab
                    // refused, setup timeout): the initial-grab
                    // specifics stay stderr-only in
                    // `warn_block_once`, so this is what makes a
                    // pause/resume re-grab failure reach the GUI
                    // when the generic warning was already spent.
                    drop(slot);
                    self.note_block_input_failure();
                    false
                }
            }
        } else {
            match slot.as_mut() {
                // Retain the client when the release is not
                // confirmed: emptying the slot first made every
                // retry a spurious success (and a fresh
                // `block_input(true)` spawn against grabs the old
                // thread still held). The next
                // `block_input(false)` re-attempts through the
                // same client; a thread that died meanwhile
                // confirms via its join handle.
                Some(client) => {
                    if client.release() {
                        *slot = None;
                        true
                    } else {
                        false
                    }
                }
                None => true,
            }
        }
    }

    // ---- clipboard ----
    // X11/XWayland: arboard's X11 selection, unchanged.
    // Wayland-native (or the portal gate forced): the Clipboard
    // portal on the combined RemoteDesktop session.
    fn clipboard_get_text(&self) -> Option<String> {
        if portal_enabled() {
            return self.portal_clipboard_get_text();
        }
        // Empty-but-readable, like the Windows/macOS backends (and
        // the mock): no selection owner, a cleared clipboard, or a
        // non-text selection (`ContentNotAvailable`) reads as
        // `Some("")` — returning `None` for an empty clipboard
        // made the TYPE TEXT snapshot `Text(None)`, whose restore
        // is a no-op, so the typed text stayed in the clipboard
        // after the dance instead of the prior empty state being
        // restored. Any other arboard failure (occupied,
        // unsupported, undecodable text, unknown) is a failed
        // read (`None`), not empty text, so it cannot masquerade
        // as an empty clipboard a snapshot would quietly
        // restore over real contents; `None` from
        // `with_clipboard` itself is "no backend at all".
        self.with_clipboard(|c| match c.get_text() {
            Ok(text) => Some(text),
            Err(arboard::Error::ContentNotAvailable) => Some(String::new()),
            Err(_) => None,
        })
        .flatten()
    }
    fn clipboard_get_text_capped(&self, max_bytes: usize) -> ClipboardTextRead {
        if portal_enabled() {
            return self.portal_clipboard_get_text_capped(max_bytes);
        }
        // X11 through arboard has no bounded read, so the capped
        // path reads the selection directly: the property size
        // (or the INCR lower bound) refuses an oversize clipboard
        // before it is drained, and an in-cap one arrives in
        // bounded chunks (`linux_x11_clipboard`). The uncapped
        // read above keeps arboard, so snapshot/restore semantics
        // are unchanged.
        warn_session_once();
        match super::linux_x11_clipboard::clipboard_get_text_capped(max_bytes) {
            Ok(read) => {
                if matches!(read, ClipboardTextRead::Text(Some(_))) {
                    // The capped read recovered after an earlier
                    // unavailable warning: a later loss warns
                    // again. `Text(None)`/`TooLarge` prove no
                    // such recovery.
                    self.warning_gate
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .forget_key("clipboard-unavailable");
                }
                read
            }
            Err(e) => {
                self.warn_backend(
                    "clipboard-unavailable",
                    format!(
                        "Linux clipboard unavailable ({e}) — \
                         clipboard commands will be no-ops"
                    ),
                );
                ClipboardTextRead::Text(None)
            }
        }
    }
    fn clipboard_set_text(&self, text: &str) {
        self.clipboard_set_text_inner(text, true);
    }
    fn clipboard_clear(&self) {
        self.clipboard_clear_inner(true);
    }
    /// `false` when the clear did not land — CLEAR CLIPBOARD
    /// warns instead of failing silently. The inner report is
    /// suppressed so the failure warns once, at the command.
    fn clipboard_try_clear(&self) -> bool {
        self.clipboard_clear_inner(false)
    }
    fn clipboard_try_set_text(&self, text: &str) -> bool {
        // Inner report suppressed: every caller of the retry loop
        // (SET/INCREMENT/TYPE TEXT) warns once on failure, like
        // the clear path — the portal arm used to warn here too.
        self.clipboard_set_text_inner(text, false)
    }
    /// `false` when the restore write did not land — the TYPE
    /// TEXT dance warns that the previous contents may be lost.
    /// The inner report is suppressed so the failure warns once,
    /// at the dance (the plain set used to warn here instead,
    /// unlike the other backends' silent restore).
    fn clipboard_try_restore_text(&self, text: &str) -> bool {
        self.clipboard_set_text_inner(text, false)
    }
    /// X11 change counter (see
    /// `linux_x11_clipboard::ClipboardChangeCounter`): XFixes
    /// ownership assertions with clipboard-manager takeovers
    /// of unchanged contents suppressed, so a same-text
    /// re-copy during the TYPE TEXT dance is positive evidence
    /// here like on Windows/macOS. `None` — text-only checks,
    /// as before — on the portal clipboard (no counter
    /// exposed), under XWayland (the bridge window's
    /// assertions cannot be told from a compositor-side
    /// persist takeover), and when the server lacks XFixes
    /// selection notify or XRes client pids.
    fn clipboard_change_counter(&self) -> Option<u64> {
        if !clipboard_counter_enabled(portal_enabled(), linux_session()) {
            return None;
        }
        self.clipboard_counter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .counter()
    }
    /// Non-text content beside/instead of the text channel,
    /// for the text-only snapshot's loss warning: the portal
    /// owner's advertised MIME types, or the X11 owner's
    /// `TARGETS`. Unknown (no owner signal yet, `TARGETS`
    /// refused, no backend) is `None` — no evidence, so the
    /// snapshot keeps its quiet text fallback.
    fn clipboard_has_non_text_content(&self) -> Option<bool> {
        if portal_enabled() {
            return self
                .with_portal(|p| Ok::<_, String>(p.clipboard_has_non_text_content()))
                .and_then(|result| result.ok())
                .flatten();
        }
        super::linux_x11_clipboard::clipboard_has_non_text_content()
    }

    // ---- screen geometry + capture ----
    fn screen_coords_physical(&self) -> bool {
        // X11 root geometry is physical px; the Wayland portal
        // reports logical stream geometry.
        !portal_enabled()
    }
    /// Right/bottom edge of the searchable screen: the X11 root
    /// (all-monitor union) or the granted portal streams' union —
    /// NOT enigo's `main_display()` first-RandR-mode size, which
    /// clamped searches to one monitor (see `X11Capture::root_size`).
    fn screen_width(&self) -> i32 {
        self.screen_bounds().right.max(0)
    }
    fn screen_height(&self) -> i32 {
        self.screen_bounds().bottom.max(0)
    }
    fn screen_bounds(&self) -> Rect {
        if portal_enabled() {
            // Only from an established session: a geometry query
            // must not pop the consent dialog by itself.
            if let Some(bounds) = self
                .portal_if_established(|p| portal_union_bounds(p.streams()))
                .flatten()
            {
                return bounds;
            }
            // Portal omitted geometry but capture is streaming:
            // frame size at the origin is the best honest extent.
            if let Some((w, h)) = self
                .portal_screen_capture_status()
                .and_then(|s| s.frame_size)
            {
                return Rect::new(0, 0, w as i32, h as i32);
            }
            return Rect::new(0, 0, 0, 0);
        }
        if let Some((w, h)) = self.with_x11(|x| x.root_size()).flatten() {
            return Rect::new(0, 0, w, h);
        }
        // Capture connection unavailable but enigo connected (or
        // vice versa): fall back to enigo's mode size rather than
        // reporting no screen at all.
        let (w, h) = self
            .with_enigo(|e| e.main_display().unwrap_or((0, 0)))
            .unwrap_or((0, 0));
        Rect::new(0, 0, w.max(0), h.max(0))
    }
    fn screen_bounds_may_establish_lazily(&self) -> bool {
        // Only the portal path has lazy bounds: empty until the
        // session is established (consent) or capture is streaming.
        // A cached deny (`Some(None)`) will not become real, so
        // searches must not probe-capture on every command; a
        // revoked session resets the slot to `None` and may
        // re-establish, so it stays lazy. X11/headless bounds are
        // final — empty there means no screen.
        if !portal_enabled() {
            return false;
        }
        let slot = self.portal.lock().unwrap_or_else(|e| e.into_inner());
        !matches!(&*slot, Some(None))
    }
    fn primary_screen_width(&self) -> i32 {
        self.primary_screen_size().0
    }
    fn primary_screen_height(&self) -> i32 {
        self.primary_screen_size().1
    }
    fn primary_screen_origin(&self) -> (i32, i32) {
        if portal_enabled() {
            // First granted stream's compositor position (the same
            // stream `primary_screen_size` measures); window
            // placement itself is compositor-controlled on Wayland.
            return self
                .portal_if_established(|p| {
                    p.streams()
                        .iter()
                        .find(|s| s.has_geometry && s.width > 0 && s.height > 0)
                        .map(|s| (s.x, s.y))
                })
                .flatten()
                .unwrap_or((0, 0));
        }
        self.with_x11(|x| x.primary_origin()).unwrap_or((0, 0))
    }
    fn monitor_rects(&self) -> Option<Vec<Rect>> {
        if portal_enabled() {
            // Granted streams with geometry, from the established
            // session only — never pop consent for a geometry query.
            let rects = self.portal_if_established(|p| {
                p.streams()
                    .iter()
                    .filter(|s| s.has_geometry && s.width > 0 && s.height > 0)
                    .map(|s| {
                        Rect::new(
                            s.x,
                            s.y,
                            s.x.saturating_add(s.width),
                            s.y.saturating_add(s.height),
                        )
                    })
                    .collect::<Vec<_>>()
            })?;
            return (!rects.is_empty()).then_some(rects);
        }
        // Active RandR CRTCs. No RandR / no active CRTC: unknown,
        // searches keep bounding-box behaviour.
        let (_, active) = self.with_x11(|x| x.primary_crtc_rects()).flatten()?;
        let rects: Vec<Rect> = active
            .into_iter()
            .map(|(x, y, w, h)| Rect::new(x, y, x.saturating_add(w), y.saturating_add(h)))
            .collect();
        (!rects.is_empty()).then_some(rects)
    }
    /// Strict variant: a rect that had to be clamped to the root
    /// window would shift the buffer origin, which this method's
    /// contract forbids — return `None` and let origin-aware
    /// callers use `capture_screen_rgb24_located`.
    fn capture_screen_rgb24(&self, rect: Rect) -> Option<ScreenCaptureRgb24> {
        let cap = self.capture_screen_rgb24_located(rect)?;
        (cap.origin_x == rect.left
            && cap.origin_y == rect.top
            && cap.image.width == rect.width()
            && cap.image.height == rect.height())
        .then_some(cap.image)
    }
    fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
        // Geometric check before any side effect, like the X11 /
        // macOS / Windows captures: an empty or inverted rect can
        // never capture, so it must not connect X11 (spurious
        // capture-unavailable warning) or establish the portal
        // session (consent dialog + PipeWire stream, with a
        // denial cached) on its way to the crop that rejects it.
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        if portal_enabled() {
            return self.portal_capture(rect);
        }
        self.with_x11(|x| x.capture(rect)).flatten()
    }
    /// 1x1 capture -> 0xRRGGBB, like the macOS backend. Off-screen
    /// coordinates yield `None` (the clamp intersection is empty),
    /// which routes `get_pixel_color` to its sentinel instead of a
    /// fake black pixel.
    fn get_pixel_rgb(&self, x: i32, y: i32) -> Option<u32> {
        let cap = self.capture_screen_rgb24_located(Rect::new(
            x,
            y,
            x.wrapping_add(1),
            y.wrapping_add(1),
        ))?;
        if cap.origin_x != x || cap.origin_y != y || cap.image.rgb24.len() < 3 {
            return None;
        }
        let b = &cap.image.rgb24;
        Some((u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]))
    }

    // ---- windows (EWMH/ICCCM, see X11Capture window ops) ----
    fn get_foreground_window_rect(&self) -> Option<Rect> {
        // A rect from a fallback determination, a frame-less
        // rect, and a could-not-determine `None` must not pass
        // silently: recording/searches would anchor to the
        // wrong window (or absolute coordinates) with no trace.
        let (rect, failure) = self.foreground_rect_checked()?;
        self.report_foreground_failure(
            "linux-foreground-rect-partial-enumeration",
            "foreground-relative coordinates and searches may use              the wrong window or none at all",
            failure,
        );
        rect.flatten()
    }
    fn foreground_window_rect_strict(&self) -> Option<Option<Rect>> {
        let (rect, failure) = match self.foreground_rect_checked() {
            Some(checked) => checked,
            // No X11 at all: no foreground window, the clean
            // absolute-move case.
            None => return None,
        };
        self.report_foreground_failure(
            "linux-foreground-rect-partial-enumeration",
            "foreground-relative coordinates and searches may use              the wrong window or none at all",
            failure,
        );
        rect
    }
    fn is_foreground_window_special(&self) -> bool {
        // No foreground window, desktop/dock, or our own process
        // (the macOS backend's pid analogue of the strip-HWND
        // check; narrowing to the strip window needs the same
        // UI<->engine plumbing macOS lacks). A determination
        // that failed partway — or a failed type/pid read on
        // the window it found — warns once instead of silently
        // anchoring recording to absolute coordinates (or to
        // our own strip); a clean determination re-arms.
        let Some((special, failure)) = self.with_x11(|x| {
            if !x.window_ops_available() {
                return (
                    true,
                    Some("window enumeration is unavailable in this session".to_string()),
                );
            }
            let atoms = x.atoms.expect("window ops available");
            let (window, failure) = x.foreground_window_checked();
            let Some(window) = window else {
                return (true, failure);
            };
            let (special_type, type_failure) = x.is_desktop_or_dock_checked(&atoms, window);
            let (own, pid_failure) = match x.prop_u32s_checked(window, atoms.net_wm_pid) {
                Ok(values) => (
                    values.and_then(|v| v.first().copied()) == Some(std::process::id()),
                    None,
                ),
                Err(detail) => (false, Some(format!("reading _NET_WM_PID failed: {detail}"))),
            };
            (
                special_type || own,
                failure.or(type_failure).or(pid_failure),
            )
        }) else {
            // No X11 at all: no foreground window exists, which
            // the Windows check also reports as special.
            return true;
        };
        self.report_foreground_failure(
            "linux-foreground-special-partial-enumeration",
            "recording may anchor to the wrong window or to              absolute coordinates",
            failure,
        );
        special
    }
    fn window_titles(&self) -> Vec<String> {
        match self
            .with_x11(|x| {
                x.window_ops_available().then(|| {
                    let (windows, failure) = x.list_windows_checked();
                    (
                        windows.into_iter().map(|(_, t)| t).collect::<Vec<_>>(),
                        failure,
                    )
                })
            })
            .flatten()
        {
            Some((titles, failure)) => {
                // A partway enumeration failure keeps the titles
                // collected before it plus a warn-once, instead
                // of a silently incomplete combo that looks like
                // the whole desktop. A clean list re-arms the
                // whole enumeration-warning family, so a
                // playback failure after this clean picker scan
                // warns again instead of staying latched.
                match failure {
                    Some(detail) => {
                        let (key, msg) = linux_window_list_enumeration_failure(&detail);
                        self.warn_backend(key, msg);
                    }
                    None => self.rearm_window_enumeration_warnings(),
                }
                titles
            }
            None => {
                // No X11 enumeration (Wayland-native/headless): the
                // window-picker combos would silently stay empty
                // (Refresh included) with no hint titles must be
                // typed by hand. Queue a GUI warning once per kind,
                // like `window_exists` does for playback.
                self.warn_backend(
                    "window-list-unavailable",
                    "the window list is unavailable in this session \
                     (Wayland-native/headless) — window-picker lists \
                     stay empty, so type the window title by hand; \
                     enable XWayland or use an X11 session for the \
                     picker"
                        .to_string(),
                );
                Vec::new()
            }
        }
    }
    fn foreground_window_title(&self) -> Option<String> {
        // IF WINDOW IN FOCUS is the playback caller: no usable
        // enumeration must warn unavailable like IF WINDOW
        // EXISTS, not silently report "not in focus" forever.
        // A connected X11 with simply no foreground window is
        // `Some((None, None))` and stays silent; a foreground
        // determination that failed partway (active-window read
        // fell back to input focus, focus/tree/title read
        // failed) warns once instead of collapsing into a
        // silent not-in-focus, and a clean determination
        // re-arms it.
        match self.with_x11(|x| {
            if !x.window_ops_available() {
                return None;
            }
            let atoms = x.atoms?;
            let (window, failure) = x.foreground_window_checked();
            let (title, title_failure) = match window {
                Some(w) => x.title_of_checked(&atoms, w),
                None => (None, None),
            };
            Some((title, failure.or(title_failure)))
        }) {
            Some(Some((title, failure))) => {
                self.report_foreground_failure(
                    "linux-window-lookup-partial-enumeration",
                    "IF WINDOW IN FOCUS may report the wrong result",
                    failure,
                );
                title
            }
            Some(None) | None => {
                self.warn_window_lookup_unavailable(&|| false);
                None
            }
        }
    }
    fn window_exists(&self, title: &str, treat_as_regex: bool) -> bool {
        // Edit-dialog Test surface: step-limit abort keeps the
        // deduplicated stderr line, no dialog stacked on the
        // edit dialog.
        self.window_exists_warned(title, treat_as_regex, None, &|| false)
    }
    fn window_exists_for_playback(&self, title: &str, treat_as_regex: bool) -> bool {
        self.window_exists_for_playback_stoppable(title, treat_as_regex, &|| false)
    }
    fn window_exists_for_playback_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        if is_stopped() {
            return false;
        }
        // The step-limit warning is suppressed when a stop lands
        // during enumeration/matching, like the unavailable
        // warning inside `window_exists_warned`.
        let warn = |key: &str, msg: String| {
            if !is_stopped() {
                self.warn_backend(key, msg);
            }
        };
        self.window_exists_warned(title, treat_as_regex, Some(&warn), is_stopped)
    }
    fn close_window_by_title(&self, title: &str, treat_as_regex: bool) {
        self.close_window_by_title_stoppable(title, treat_as_regex, &|| false);
    }
    fn close_window_by_title_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if is_stopped() {
            return;
        }
        let warn = |key: &str, msg: String| {
            if !is_stopped() {
                self.warn_backend(key, msg);
            }
        };
        let outcome = self.with_x11(|x| {
            if !x.window_ops_available() {
                return WindowOpOutcome::Unavailable;
            }
            let (found, failure) =
                x.find_window_checked(title, treat_as_regex, Some(&warn), is_stopped);
            // Re-check after enumeration: no close after abort.
            let result = match found {
                Some(w) if !is_stopped() => Some(x.close_window(w)),
                _ => None,
            };
            linux_window_op_outcome("close window", title, found.is_some(), failure, result)
        });
        self.report_window_op("close window", title, outcome, is_stopped);
    }
    fn switch_to_window_by_title(&self, title: &str, treat_as_regex: bool) {
        self.switch_to_window_by_title_stoppable(title, treat_as_regex, &|| false);
    }
    fn switch_to_window_by_title_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if is_stopped() {
            return;
        }
        let warn = |key: &str, msg: String| {
            if !is_stopped() {
                self.warn_backend(key, msg);
            }
        };
        let outcome = self.with_x11(|x| {
            if !x.window_ops_available() {
                return WindowOpOutcome::Unavailable;
            }
            let (found, failure) =
                x.find_window_checked(title, treat_as_regex, Some(&warn), is_stopped);
            let result = match found {
                Some(w) if !is_stopped() => Some(x.switch_to_window(w)),
                _ => None,
            };
            linux_window_op_outcome("switch to window", title, found.is_some(), failure, result)
        });
        self.report_window_op("switch to window", title, outcome, is_stopped);
    }
    fn set_window_rect_by_title(
        &self,
        title: &str,
        treat_as_regex: bool,
        state: i32,
        rect: Option<Rect>,
    ) {
        self.set_window_rect_by_title_stoppable(title, treat_as_regex, state, rect, &|| false);
    }
    fn set_window_rect_by_title_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        state: i32,
        rect: Option<Rect>,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if is_stopped() {
            return;
        }
        let warn = |key: &str, msg: String| {
            if !is_stopped() {
                self.warn_backend(key, msg);
            }
        };
        // Two enumeration passes like the Windows backend
        // (`SetWindowStateWindowByCaption` then
        // `ResizeWindowByCaption`): the state change can alter
        // stacking, so the rect leg re-finds its window. Each leg
        // re-checks the stop flag after its enumeration, so a
        // stop during either pass suppresses that leg (and the
        // rect leg entirely) instead of moving after the abort.
        let outcome = self.with_x11(|x| {
            if !x.window_ops_available() {
                return WindowOpOutcome::Unavailable;
            }
            let (state_found, state_failure) =
                x.find_window_checked(title, treat_as_regex, Some(&warn), is_stopped);
            let state_result = match state_found {
                Some(w) if !is_stopped() => Some(x.set_window_state(w, state)),
                _ => None,
            };
            let state_outcome = linux_window_op_outcome(
                "move window",
                title,
                state_found.is_some(),
                state_failure,
                state_result,
            );
            let Some(r) = rect else {
                return state_outcome;
            };
            if is_stopped() {
                return state_outcome;
            }
            let (rect_found, rect_failure) =
                x.find_window_checked(title, treat_as_regex, Some(&warn), is_stopped);
            let rect_result = match rect_found {
                Some(w) if !is_stopped() => Some(x.move_resize(w, r)),
                _ => None,
            };
            let rect_outcome = linux_window_op_outcome(
                "move window",
                title,
                rect_found.is_some(),
                rect_failure,
                rect_result,
            );
            combine_move_window_outcomes(state_outcome, rect_outcome)
        });
        self.report_window_op("move window", title, outcome, is_stopped);
    }
    fn window_info_by_title(&self, caption: &str) -> Option<(i32, Rect)> {
        // MOVE dialog get-position probe: a failed enumeration
        // must not collapse into a silent not-found (the form
        // zeroing its fields), a match collected before a
        // partway failure fills the fields from a window that
        // may not be the intended one, and a matched window
        // whose state/rect reads then fail fills the fields
        // with a defaulted Normal / empty or frame-less rect —
        // warn once naming the caption in every case, and
        // re-arm after a clean probe.
        let probe = self.with_x11(|x| {
            if !x.window_ops_available() {
                return None;
            }
            let (found, failure) = x.find_window_checked(caption, false, None, &|| false);
            let mut warnings: Vec<String> = Vec::new();
            if let Some(detail) = failure {
                warnings.push(if found.is_some() {
                    linux_window_match_partial_enumeration_warning(caption, &detail).1
                } else {
                    linux_window_lookup_enumeration_failure(caption, &detail)
                });
            }
            let info = found.map(|w| {
                let (state, state_failure) = x.state_of_checked(w);
                let (rect, rect_failure) = match x.rect_of_checked(w) {
                    Ok(Some((rect, failure))) => (rect, failure),
                    Ok(None) => (
                        Rect::EMPTY,
                        Some(
                            "the window disappeared before its position                              could be read"
                                .to_string(),
                        ),
                    ),
                    Err(detail) => (Rect::EMPTY, Some(detail)),
                };
                let details: Vec<String> =
                    [state_failure, rect_failure].into_iter().flatten().collect();
                if !details.is_empty() {
                    warnings.push(format!(
                        "window {caption:?} matched, but its state/position                          could not be fully read ({}) — the fields shown                          may not describe that window",
                        details.join("; ")
                    ));
                }
                (state, rect)
            });
            Some((info, warnings))
        });
        match probe {
            Some(Some((info, warnings))) => {
                if warnings.is_empty() {
                    self.rearm_window_enumeration_warnings();
                } else {
                    for msg in warnings {
                        self.warn_backend("linux-window-info-unavailable", msg);
                    }
                }
                info
            }
            Some(None) | None => {
                self.warn_backend(
                    "linux-window-info-unavailable",
                    format!(
                        "could not check whether window {caption:?} exists: \
                         window enumeration is unavailable in this session \
                         (Wayland-native/headless) — this is not a \
                         \"window not found\" result"
                    ),
                );
                None
            }
        }
    }

    // ---- processes / launchers: real already in HeadlessHost ----
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        self.process_exists_stoppable(name, treat_as_regex, &|| false)
    }
    fn process_exists_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        if is_stopped() {
            return false;
        }
        // Playback (WAIT FOR PROCESS polls this): queue the
        // warn-once GUI warning for an unevaluatable pattern
        // and for a match collected before a partway `/proc`
        // failure, instead of the headless inner host's
        // stderr-only log. The warning is suppressed when a
        // stop lands during enumeration/matching, like the
        // window query above. A failed/partial `/proc` scan
        // with no match panics naming the searched process (a
        // command error) instead of reporting a not-found the
        // scan cannot support — unless a stop landed during
        // the scan, which ends the wait quietly instead. A
        // clean scan re-arms the partial-scan warning.
        // A stop landing during the `/proc` scan or the
        // candidate scan abandons the poll (no verdict, no
        // warning, no scan-failure panic): the enumeration
        // polls per pid and the matcher per candidate.
        linux_process_exists_from_stoppable(
            linux_process_enumeration_stoppable(is_stopped),
            name,
            treat_as_regex,
            Some(&|key, msg| {
                if !is_stopped() {
                    self.warn_backend(key, msg);
                }
            }),
            Some(&|_| self.rearm_process_enumeration_warnings()),
            is_stopped,
        )
    }
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        // Test-button variant: a match collected before a
        // partway `/proc` failure is `Some(true)` with the
        // deduplicated stderr warning (no GUI sink on this
        // surface), and a clean scan re-arms the GUI gate too,
        // so neither surface leaves the other's partial-scan
        // warning latched.
        linux_process_exists_checked_from(
            linux_process_enumeration(),
            name,
            treat_as_regex,
            None,
            Some(&|_| self.rearm_process_enumeration_warnings()),
        )
    }
    /// IF PROCESS EXISTS playback: checked matching, GUI warning.
    /// `None` is the pattern only; a failed/partial `/proc` scan
    /// with no match panics naming the searched process instead
    /// of collapsing into the invalid-pattern `None`, and a
    /// match collected before a partway failure warns once. A
    /// clean scan re-arms that warning.
    fn process_exists_checked_for_playback(
        &self,
        name: &str,
        treat_as_regex: bool,
    ) -> Option<bool> {
        self.process_exists_checked_for_playback_stoppable(name, treat_as_regex, &|| false)
    }
    fn process_exists_checked_for_playback_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Option<bool> {
        if is_stopped() {
            return Some(false);
        }
        // A stop landing during the `/proc` scan or the
        // candidate scan abandons the check (no verdict, no
        // warning, no scan-failure panic): the enumeration
        // polls per pid, the matcher per candidate, and the
        // warn-once GUI warning is suppressed for the abort.
        linux_process_exists_checked_playback_from_stoppable(
            linux_process_enumeration_stoppable(is_stopped),
            name,
            treat_as_regex,
            Some(&|key, msg| {
                if !is_stopped() {
                    self.warn_backend(key, msg);
                }
            }),
            Some(&|_| self.rearm_process_enumeration_warnings()),
            is_stopped,
        )
    }
    fn process_names(&self) -> Vec<String> {
        // The picker combo is populated on the UI thread: a
        // failed/partial `/proc` scan degrades to the names that
        // could be read plus a warn-once warning instead of a
        // silently empty/incomplete list. A clean scan re-arms
        // the whole process-enumeration family, so a playback
        // partial-scan failure after this clean picker scan
        // warns again instead of staying latched.
        let enumeration = linux_process_enumeration();
        match &enumeration.failure {
            None => self.rearm_process_enumeration_warnings(),
            Some(detail) => {
                let (key, msg) = linux_process_list_enumeration_failure(detail);
                self.warn_backend(key, msg);
            }
        }
        enumeration.names
    }
    fn open_url(&self, url: &str) {
        self.inner.open_url(url);
    }
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        self.inner.open_url_checked(url)
    }
    fn open_url_checked_stoppable(
        &self,
        url: &str,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        self.inner.open_url_checked_stoppable(url, is_stopped)
    }
    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        // Playback swallows launch failure (specified
        // `try { } catch { }`), but the failure must not pass
        // silently while the macro carries on against a window
        // that never opened. The inner headless arm only logs to
        // stderr — invisible in the GUI app — so report here
        // instead: log every failure, queue the first for the
        // GUI, like the Windows/macOS arms.
        match self.inner.open_file_checked(path, arguments, run_as_admin) {
            Ok(()) => self.forget_warning_keys(&["open-file-failed"]),
            Err(e) => self.log_and_queue_first_warning(
                "open-file-failed",
                format!("could not open {path}: {e}"),
            ),
        }
    }
    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        self.inner.open_file_checked(path, arguments, run_as_admin)
    }
    fn open_file_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        // Same reporting as `open_file`, over the stoppable launch.
        // A stop landing during the launcher wait, with the
        // launcher then exiting nonzero, stays silent instead of
        // queueing the failure warning for the abort.
        match self
            .inner
            .open_file_checked_stoppable(path, arguments, run_as_admin, is_stopped)
        {
            Ok(()) => self.forget_warning_keys(&["open-file-failed"]),
            Err(e) if !is_stopped() => self.log_and_queue_first_warning(
                "open-file-failed",
                format!("could not open {path}: {e}"),
            ),
            Err(_) => {}
        }
    }
    fn open_file_checked_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        self.inner
            .open_file_checked_stoppable(path, arguments, run_as_admin, is_stopped)
    }

    // ---- misc ----
    fn is_wait_cursor(&self) -> bool {
        // WAIT FOR CURSOR: the Windows check is `hCursor == IDC_WAIT`
        // (the hourglass alone — IDC_APPSTARTING, arrow+hourglass,
        // does not count). The X11 equivalent is the cursor's XFixes
        // name: the core font cursor is "watch", themed cursors use
        // "wait" (both name the same hourglass); "progress" is the
        // IDC_APPSTARTING analogue and deliberately does not count.
        // No name (unnamed cursor), no XFixes, or a Wayland-native
        // session (the portal has no cursor query) reads as not-wait;
        // the no-XFixes / Wayland cases report
        // `wait_cursor_supported() == false` so the command warns
        // once instead of silently no-oping.
        if portal_enabled() {
            return false;
        }
        self.with_x11(|x| {
            use x11rb::protocol::xfixes::ConnectionExt as _;
            if !x.xfixes {
                return None;
            }
            let reply = x
                .conn
                .xfixes_get_cursor_image_and_name()
                .ok()?
                .reply()
                .ok()?;
            Some(is_wait_cursor_name(&reply.name))
        })
        .flatten()
        .unwrap_or(false)
    }
    fn wait_cursor_supported(&self) -> bool {
        // Mirror `is_wait_cursor`'s gates: the XFixes cursor-name
        // query needs an X11 connection with XFixes, and the portal
        // (Wayland-native) path has no cursor query at all. Without
        // either, WAIT FOR CURSOR warns once instead of silently
        // no-oping (see the command).
        !portal_enabled() && self.with_x11(|x| x.xfixes).unwrap_or(false)
    }
    fn set_keep_awake(&self, awake: bool) {
        let mut state = self.keep_awake.lock().unwrap_or_else(|e| e.into_inner());
        if awake {
            if state.acquire() {
                drop(state);
                self.forget_warning_keys(&["keep-awake"]);
            } else {
                drop(state);
                self.warn_backend(
                    "keep-awake",
                    "could not inhibit idle sleep/screensaver (no session bus \
                     or logind); a long macro may be interrupted by sleep or \
                     screen lock"
                        .to_string(),
                );
            }
        } else {
            state.release();
        }
    }
    fn shutdown_system(&self, code: i32) {
        self.shutdown_system_stoppable(code, &|| false);
    }
    fn shutdown_system_stoppable(&self, code: i32, is_stopped: &dyn Fn() -> bool) {
        self.shutdown_system_with(code, is_stopped, run_system_command_stoppable);
    }
    fn lock_workstation(&self) {
        self.lock_workstation_stoppable(&|| false);
    }
    fn lock_workstation_stoppable(&self, is_stopped: &dyn Fn() -> bool) {
        self.lock_workstation_with(is_stopped, run_system_command_stoppable);
    }
    fn connect_vpn(&self, name: &str) {
        self.connect_vpn_stoppable(name, &|| false);
    }
    fn connect_vpn_stoppable(&self, name: &str, is_stopped: &dyn Fn() -> bool) {
        // NetworkManager is the Linux analogue of the RAS phonebook.
        // Like the Windows dial dialog this blocks until activation
        // completes or fails (`--wait` bounds it), and a failure is
        // a playback error — the following commands must not run
        // believing the VPN is up. `id` keeps a connection name
        // starting with `-` from being parsed as an option.
        // Stoppable wait: a stop during the up-to-65 s activation
        // abandons it silently — no already-active probe and no
        // playback error for an abort the user asked for. The
        // activation already issued to NetworkManager is left to
        // settle on its own; killing the `nmcli` client would not
        // retract it.
        if let SystemCommandOutcome::Done(Err(e)) = run_system_command_stoppable(
            &["nmcli", "--wait", "60", "connection", "up", "id", name],
            std::time::Duration::from_secs(65),
            is_stopped,
        ) {
            if is_stopped() {
                return;
            }
            // Already-active is success, not failure: `nmcli
            // connection up` errors ("Connection ... is already
            // active") when the VPN is already up — autoconnect, a
            // previous macro run — while the Windows dial dialog
            // and macOS `scutil --nc start` both treat that state
            // as connected. The macro's goal (VPN up) is met, so
            // only report the error when the connection is not in
            // fact active now.
            // The probe itself polls stop too: it can block for
            // its full 10 s on a wedged NetworkManager, and a
            // stop during it must end playback promptly instead
            // of waiting the probe out. It is read-only, so the
            // helper is killed, and `None` (stopped) abandons
            // the command with no error and no further action.
            let already_active = nmcli_already_active_stoppable(
                &[
                    "nmcli",
                    "-t",
                    "-f",
                    "NAME,UUID",
                    "connection",
                    "show",
                    "--active",
                ],
                std::time::Duration::from_secs(10),
                name,
                is_stopped,
            );
            match already_active {
                None => return,
                Some(true) => {}
                // Name the connection, like the Windows dial arm:
                // the helper error alone ("failed to run nmcli:
                // ...", a bare exit status, a timeout) identifies
                // none of a macro's several DIAL-UP/VPN commands
                // when nmcli prints nothing.
                Some(false) if !is_stopped() => panic!("{}", vpn_connect_failure(name, &e)),
                Some(false) => {}
            }
        }
    }
    fn tick_count(&self) -> i64 {
        self.inner.tick_count()
    }
    fn last_injected_input_ms(&self) -> i64 {
        self.last_injected_ms.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drain queued warnings minus the process-wide session
    /// diagnostic: it is stashed once per process and whichever
    /// host drains first receives it, so exact-count assertions
    /// about other warnings must not depend on test order or on
    /// whether this machine has a DISPLAY.
    fn drain_warnings(host: &LinuxHost) -> Vec<String> {
        host.take_backend_warnings()
            .into_iter()
            .filter(|w| {
                ![
                    "Wayland session with XWayland",
                    "native Wayland session without XWayland",
                    "no X11 DISPLAY \u{2014} Linux input injection",
                ]
                .iter()
                .any(|needle| w.contains(needle))
            })
            .collect()
    }

    #[test]
    fn clipboard_serve_env_requires_exactly_one() {
        use std::ffi::OsStr;
        assert!(clipboard_serve_requested(Some(OsStr::new("1"))));
        // Empty/`0`/garbage values leaked into the environment must
        // not turn `--help` (or any run) into a stdin-blocking
        // clipboard helper.
        assert!(!clipboard_serve_requested(None));
        assert!(!clipboard_serve_requested(Some(OsStr::new(""))));
        assert!(!clipboard_serve_requested(Some(OsStr::new("0"))));
        assert!(!clipboard_serve_requested(Some(OsStr::new("true"))));
    }

    #[test]
    fn backend_warnings_queue_once_per_kind() {
        // Portal failures must reach the GUI once per distinct
        // warning — a FIND PIXEL poll or injection loop re-hitting
        // the same denial must not queue a dialog per call, and
        // draining must not resurrect already-shown warnings.
        let host = LinuxHost::new();
        host.warn_backend("portal-injection", "denied".to_string());
        host.warn_backend("portal-injection", "denied".to_string());
        host.warn_backend("portal-capture", "no stream".to_string());
        assert_eq!(drain_warnings(&host), vec!["denied", "no stream"]);
        assert!(drain_warnings(&host).is_empty());
        host.warn_backend("portal-injection", "denied".to_string());
        assert!(drain_warnings(&host).is_empty());
    }

    #[test]
    fn backend_warnings_queue_per_subject_within_kind() {
        // Same kind, different subject (the file that failed to
        // open): each gets its own GUI warning; the exact repeat
        // of one subject stays deduplicated so a loop cannot spam.
        let host = LinuxHost::new();
        host.warn_backend(
            "open-file-failed",
            "could not open /tmp/a.txt: missing".to_string(),
        );
        host.warn_backend(
            "open-file-failed",
            "could not open /tmp/b.txt: missing".to_string(),
        );
        host.warn_backend(
            "open-file-failed",
            "could not open /tmp/a.txt: missing".to_string(),
        );
        assert_eq!(
            drain_warnings(&host),
            vec![
                "could not open /tmp/a.txt: missing",
                "could not open /tmp/b.txt: missing"
            ]
        );
        assert!(drain_warnings(&host).is_empty());
    }

    #[test]
    fn backend_warnings_queue_bounded_escaped_line_dedup_on_raw() {
        // A warning embedding an untrusted subject (path/title/
        // OS error) must reach the GUI queue as one bounded
        // escaped line, like the headless default — while dedup
        // still keys on the raw message, so two subjects that
        // render alike past the elision warn separately and an
        // exact repeat stays silent. Ordinary text is verbatim
        // (pinned by the queue tests above).
        let host = LinuxHost::new();
        host.warn_backend(
            "open-file-failed",
            "could not open /tmp/a\nopenrecorder: warning: forged\u{1b}[31m\u{202e}x: missing"
                .to_string(),
        );
        let long_a = format!(
            "could not open /tmp/{}a{}.txt: missing",
            "x".repeat(500),
            "y".repeat(500)
        );
        let long_b = format!(
            "could not open /tmp/{}b{}.txt: missing",
            "x".repeat(500),
            "y".repeat(500)
        );
        host.warn_backend("open-file-failed", long_a.clone());
        host.warn_backend("open-file-failed", long_b);
        host.warn_backend("open-file-failed", long_a);
        // The pending-stash drain and the log-every-time path
        // render the same way.
        host.queue_pending_backend_warnings(vec![(
            "portal-hotkeys".to_string(),
            "denied\r\nforged".to_string(),
        )]);
        host.log_and_queue_first_warning(
            "shutdown-failed",
            format!("shutdown failed: {}\u{200b}", "y".repeat(600)),
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 5, "warnings: {warnings:?}");
        assert_eq!(
            warnings[0],
            "could not open /tmp/a\\nopenrecorder: warning: forged\\u{1b}[31m\\u{202e}x: missing"
        );
        // Rendered alike past the elision, yet both queued.
        assert_eq!(warnings[1], warnings[2]);
        assert!(warnings[1].chars().count() <= 384, "{}", warnings[1]);
        assert!(warnings[1].contains('\u{2026}'));
        assert_eq!(warnings[3], "denied\\r\\nforged");
        assert!(warnings[4].chars().count() <= 384, "{}", warnings[4]);
        assert!(!warnings[4].contains('\u{200b}'));
        assert!(warnings
            .iter()
            .all(|w| !w.contains('\n') && !w.contains('\r')));
    }

    #[test]
    fn backend_warnings_cap_dialogs_per_kind_with_summary() {
        // A macro failing on many distinct subjects of one kind
        // must not queue a dialog per subject: the first few
        // queue, then one summary, and the rest stay log-only.
        let host = LinuxHost::new();
        for i in 0..12 {
            host.warn_backend(
                "open-file-failed",
                format!("could not open /tmp/{i}.txt: missing"),
            );
        }
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 6, "warnings: {warnings:?}");
        assert!(warnings[5].contains("log only"), "warnings: {warnings:?}");
        // A different kind still gets its own warning afterwards.
        host.warn_backend("lock-failed", "workstation is NOT locked".to_string());
        assert_eq!(drain_warnings(&host), vec!["workstation is NOT locked"]);
    }

    #[test]
    fn pending_backend_warnings_queue_once_per_kind_without_prefix() {
        // Session diagnostic / block-input re-grab are raised with
        // no host reachable and stashed process-wide; the drain
        // folds them into the GUI queue once per key, with the
        // stderr prefix stripped, and a second drain (or a repeat
        // stash of the same kind) queues nothing new.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        stash_pending_into(
            &slot,
            "linux-session",
            "openrecorder: warning: native Wayland session without XWayland \u{2026}",
        );
        stash_pending_into(
            &slot,
            "linux-session",
            "openrecorder: warning: native Wayland session without XWayland \u{2026}",
        );
        stash_pending_into(
            &slot,
            "block-input-regrab",
            "openrecorder: warning: Linux block_input could not grab a newly attached X11 input device",
        );
        let pending = std::mem::take(&mut slot.lock().unwrap().pending);
        assert_eq!(pending.len(), 2, "pending: {pending:?}");
        assert!(pending.iter().all(|(_, m)| !m.starts_with("openrecorder:")));
        let host = LinuxHost::new();
        host.queue_pending_backend_warnings(pending.clone());
        host.queue_pending_backend_warnings(pending);
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("could not grab a newly attached"));
        assert!(drain_warnings(&host).is_empty());
    }

    #[test]
    fn host_creation_raises_session_diagnostic_once() {
        // The GUI and launcher create their host at startup, so
        // host creation itself must raise the session diagnostic:
        // on Wayland-native the portal hotkey/screen paths never
        // touch `warn_session_once`, on XWayland only a bound
        // hotkey chord reaches it, and an empty launcher store
        // registers nothing — waiting for the first backend op
        // left those users unwarned until record/play (or
        // forever). The raise stashes process-wide; the first
        // GUI tick drains it into the warn-once dialog queue.
        let once = std::sync::Once::new();
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let host = LinuxHost::new_with_session(LinuxSession::WaylandNative, &once, &pending);
        // A second host (or a later backend op re-raising through
        // the same `Once`) must not queue a duplicate dialog.
        let _second = LinuxHost::new_with_session(LinuxSession::WaylandNative, &once, &pending);
        let stashed = std::mem::take(&mut pending.lock().unwrap().pending);
        assert_eq!(stashed.len(), 1, "stashed: {stashed:?}");
        assert_eq!(stashed[0].0, "linux-session");
        assert!(
            stashed[0]
                .1
                .contains("native Wayland session without XWayland"),
            "{stashed:?}"
        );
        assert!(!stashed[0].1.starts_with("openrecorder:"), "{stashed:?}");
        // Draining folds it into the GUI queue exactly once.
        host.queue_pending_backend_warnings(stashed.clone());
        host.queue_pending_backend_warnings(stashed);
        let warnings: Vec<_> = host
            .take_backend_warnings()
            .into_iter()
            .filter(|w| w.contains("native Wayland session without XWayland"))
            .collect();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(host
            .take_backend_warnings()
            .iter()
            .all(|w| !w.contains("native Wayland session without XWayland")));

        // XWayland warns at creation too (not only via a bound
        // hotkey); a real X11 session stays silent; headless
        // raises the stderr diagnostic (no GUI drains it there).
        for (session, needle) in [
            (
                LinuxSession::WaylandXWayland,
                Some("Wayland session with XWayland"),
            ),
            (LinuxSession::X11, None),
            (LinuxSession::Headless, Some("no X11 DISPLAY")),
        ] {
            let once = std::sync::Once::new();
            let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
            let _host = LinuxHost::new_with_session(session, &once, &pending);
            let pending_guard = pending.lock().unwrap();
            let stashed = &pending_guard.pending;
            match needle {
                Some(needle) => {
                    assert_eq!(stashed.len(), 1, "{session:?}: {stashed:?}");
                    assert!(stashed[0].1.contains(needle), "{session:?}: {stashed:?}");
                }
                None => assert!(stashed.is_empty(), "{session:?}: {stashed:?}"),
            }
        }
    }

    #[test]
    fn block_regrab_warning_stashes_pending_once_per_kind() {
        // Both re-grab failure arms (refused grab and failed
        // device query on hotplug) warn through this path: the
        // first claim stashes the GUI warning (prefix stripped),
        // repeats claim nothing, and an initial-grab kind stays
        // stderr-only because playback already queues the generic
        // block-input-unavailable warning for it.
        let warned: Mutex<Option<BlockWarningLatch>> = Mutex::new(None);
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            BLOCK_INPUT_REGRAB_WARNING,
        ));
        assert!(!warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            BLOCK_INPUT_REGRAB_WARNING,
        ));
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-grab-failed",
            "openrecorder: warning: initial grab failed",
        ));
        let pending_guard = pending.lock().unwrap();
        let pending = &pending_guard.pending;
        assert_eq!(pending.len(), 1, "pending: {pending:?}");
        assert_eq!(pending[0].0, "block-input-regrab");
        assert!(pending[0].1.contains("newly attached"), "{pending:?}");
        assert!(!pending[0].1.starts_with("openrecorder:"), "{pending:?}");
    }

    #[test]
    fn block_reblock_failure_warns_even_after_generic_was_spent() {
        // Pause/resume re-grab: an earlier failed run already
        // claimed playback's generic block-input-unavailable
        // warning, a later run blocked fine, then the resume
        // re-grab failed. That used to be GUI-silent (generic
        // deduplicated for the host's lifetime, initial-grab
        // specifics stderr-only) while the user believed input
        // was blocked.
        let host = LinuxHost::new();
        // Never succeeded: silent here, playback's generic
        // warning is the one that shows.
        host.note_block_input_failure();
        assert!(drain_warnings(&host).is_empty());
        host.warn_backend(
            "block-input-unavailable",
            "Block keyboard/mouse input during playback is unavailable \
             on this host — physical input will not be blocked while \
             the macro plays"
                .to_string(),
        );
        assert_eq!(drain_warnings(&host).len(), 1);
        // Success, then a failed re-grab: the re-block warning
        // queues under its own key.
        host.note_block_input_success();
        host.note_block_input_failure();
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("could not re-block"), "{warnings:?}");
        // No success since that failure: repeated failures stay
        // silent instead of dialoguing per resume attempt.
        host.note_block_input_failure();
        assert!(drain_warnings(&host).is_empty());
        // A second success-to-failure transition warns again:
        // blocking demonstrably worked in between, so this
        // failure is fresh information, not a repeat — it used
        // to stay silent once both warnings were spent.
        host.note_block_input_success();
        host.note_block_input_failure();
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("could not re-block"), "{warnings:?}");
        // But re-arming does not refund the gate's per-kind
        // dialog cap: a flapping grab dialogs a bounded number
        // of times, queues the cap summary once, then goes
        // log-only instead of dialoguing per transition forever.
        let mut dialogs = 2; // the two re-block warnings above
        let mut summaries = 0;
        for _ in 0..10 {
            host.note_block_input_success();
            host.note_block_input_failure();
            for warning in drain_warnings(&host) {
                if warning.contains("could not re-block") {
                    dialogs += 1;
                } else {
                    summaries += 1;
                }
            }
        }
        assert_eq!(dialogs, crate::host::MAX_WARNING_DIALOGS_PER_KIND);
        assert_eq!(summaries, 1);
    }

    #[test]
    fn block_reblock_failure_first_time_collapses_with_generic() {
        // First failure ever is the resume re-grab (start blocked
        // fine): queueing the generic here and playback queueing
        // the identical generic right after must show exactly
        // one dialog, not two for the same refusal.
        let host = LinuxHost::new();
        host.note_block_input_success();
        host.note_block_input_failure();
        host.queue_backend_warning(
            "block-input-unavailable",
            "Block keyboard/mouse input during playback is unavailable \
             on this host — physical input will not be blocked while \
             the macro plays"
                .to_string(),
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("unavailable"), "{warnings:?}");
        // The next success-to-failure transition still warns,
        // under the re-block key (the generic stays spent, so
        // playback's identical queue remains the duplicate).
        host.note_block_input_success();
        host.note_block_input_failure();
        host.queue_backend_warning(
            "block-input-unavailable",
            "Block keyboard/mouse input during playback is unavailable \
             on this host — physical input will not be blocked while \
             the macro plays"
                .to_string(),
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("could not re-block"), "{warnings:?}");
    }

    #[test]
    fn block_hotplug_watch_failure_has_own_pending_key() {
        // The hotplug-watch failure is a different cause from a
        // refused re-grab, so it stashes under its own key and
        // neither swallows the other.
        let warned: Mutex<Option<BlockWarningLatch>> = Mutex::new(None);
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-hotplug-watch",
            "openrecorder: warning: Linux block_input could not watch \
             for newly attached X11 input devices",
        ));
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            BLOCK_INPUT_REGRAB_WARNING,
        ));
        let pending_guard = pending.lock().unwrap();
        let pending = &pending_guard.pending;
        assert_eq!(pending.len(), 2, "pending: {pending:?}");
        assert_eq!(pending[0].0, "block-input-hotplug-watch");
        assert_eq!(pending[1].0, "block-input-regrab");
    }

    #[test]
    fn session_diagnostic_and_portal_warning_do_not_swallow_each_other() {
        // The session diagnostic (stashed at host creation,
        // before the GUI queue drains) and a later portal
        // degradation are distinct warnings: both must reach
        // the GUI exactly once, neither deduping the other.
        let once = std::sync::Once::new();
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let host = LinuxHost::new_with_session(LinuxSession::WaylandNative, &once, &pending);
        let stashed = std::mem::take(&mut pending.lock().unwrap().pending);
        host.queue_pending_backend_warnings(stashed);
        host.warn_backend(
            "portal-injection",
            "Wayland portal input injection unavailable (denied)".to_string(),
        );
        let warnings: Vec<_> = host
            .take_backend_warnings()
            .into_iter()
            .filter(|w| {
                w.contains("native Wayland session") || w.contains("portal input injection")
            })
            .collect();
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
    }

    #[test]
    fn pending_warning_warns_once_per_kind_and_subject() {
        // Portal hotkey/input-capture failures are raised on
        // manager threads with no host reachable, like the
        // session diagnostic: each kind+subject logs and stashes
        // for the GUI exactly once while pending, and one kind
        // (or subject) must not swallow another.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkeys-session-closed",
            "openrecorder: warning: the desktop closed the global-shortcut session",
        ));
        assert!(!warn_pending_once_into(
            &slot,
            "portal-hotkeys-session-closed",
            "openrecorder: warning: the desktop closed the global-shortcut session",
        ));
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: the desktop did not bind global hotkey Record",
        ));
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: the desktop did not bind global hotkey Play",
        ));
        let slot_guard = slot.lock().unwrap();
        let pending = &slot_guard.pending;
        assert_eq!(pending.len(), 3, "pending: {pending:?}");
        assert!(pending.iter().all(|(_, m)| !m.starts_with("openrecorder:")));
    }

    #[test]
    fn pending_warning_stash_caps_distinct_subjects() {
        // The stash is process-wide and only drained by a GUI
        // host's `take_backend_warnings`: headless runs never
        // drain it, so distinct subjects (one failing path or
        // chord after another) must not accumulate without
        // bound. Keep the first few per kind — enough for the
        // host gate's per-kind dialogs plus its summary — and
        // cap the total across kinds, mirroring the gate.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        for i in 0..100 {
            stash_pending_into(&slot, "open-file-xdg-open-fallback", &format!("path {i}"));
        }
        {
            let slot_guard = slot.lock().unwrap();
            let pending = &slot_guard.pending;
            assert_eq!(pending.len(), 6, "pending: {pending:?}");
            assert_eq!(pending[0].1, "path 0", "first subjects are kept");
            assert_eq!(pending[5].1, "path 5", "pending: {pending:?}");
        }
        // One kind filling its share must not starve other
        // kinds, but the total still caps.
        for kind in 0..100 {
            stash_pending_into(&slot, &format!("kind-{kind}"), "boom");
        }
        let slot_guard = slot.lock().unwrap();
        let pending = &slot_guard.pending;
        assert_eq!(pending.len(), 64, "pending len {}", pending.len());
        assert!(
            pending.iter().any(|(k, _)| k == "kind-0"),
            "later kinds still stash: {pending:?}"
        );
    }

    #[test]
    fn pending_warning_past_stash_cap_still_logs() {
        // Past the stash cap a new distinct warning is log-only
        // (the host gate's tracking-cap rule): it still claims
        // the log line — headless stderr is its only surface —
        // and a repeat logs again because nothing retained it,
        // while a repeat of a stashed warning stays silent.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        for i in 0..6 {
            assert!(warn_pending_once_into(
                &slot,
                "open-file-elevated-failed",
                &format!("openrecorder: warning: path {i}"),
            ));
        }
        assert!(!warn_pending_once_into(
            &slot,
            "open-file-elevated-failed",
            "openrecorder: warning: path 0",
        ));
        assert!(warn_pending_once_into(
            &slot,
            "open-file-elevated-failed",
            "openrecorder: warning: path 99",
        ));
        assert!(warn_pending_once_into(
            &slot,
            "open-file-elevated-failed",
            "openrecorder: warning: path 99",
        ));
        assert_eq!(slot.lock().unwrap().pending.len(), 6);
    }

    #[test]
    fn pending_warning_stash_bounds_stored_message() {
        // A subject can be arbitrarily long (a macro-supplied
        // path, an OS error string); the rendered line elides
        // to a few hundred chars, so retaining the raw message
        // whole would keep unbounded text per stashed entry.
        // Folding must keep subjects differing only past the
        // stored bound distinct — the direct queue path
        // judges them distinct — while an exact repeat still
        // dedups.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let long = format!("{}tail-a", "x".repeat(100_000));
        assert!(stash_pending_into(
            &slot,
            "open-file-xdg-open-fallback",
            &long
        ));
        assert!(!stash_pending_into(
            &slot,
            "open-file-xdg-open-fallback",
            &long
        ));
        let other = format!("{}tail-b", "x".repeat(100_000));
        assert!(stash_pending_into(
            &slot,
            "open-file-xdg-open-fallback",
            &other
        ));
        let slot_guard = slot.lock().unwrap();
        let pending = &slot_guard.pending;
        assert_eq!(pending.len(), 2, "pending: {pending:?}");
        assert!(
            pending.iter().all(|(_, m)| m.chars().count() <= 1024),
            "stored lengths: {:?}",
            pending
                .iter()
                .map(|(_, m)| m.chars().count())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pending_warning_forgets_are_capped() {
        // Pending re-arms are the other process-wide stash:
        // distinct keys must not accumulate without bound
        // either. Dropping a re-arm past the cap only leaves
        // that kind latched; removing its pending copy still
        // happens.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        stash_pending_into(&slot, "kind-199", "boom");
        for kind in 0..200 {
            forget_pending_warning_key_into(&slot, &format!("kind-{kind}"));
        }
        assert!(slot.lock().unwrap().pending.is_empty());
        assert_eq!(slot.lock().unwrap().forgets.len(), 64);
    }

    #[test]
    fn pending_warning_stash_bounds_stored_key() {
        // The message bound does not bound the key: a key
        // carrying a dynamic subject (the gate's documented
        // `kind:subject` form, e.g. a pattern) was retained
        // verbatim per stashed entry, so 64 entries could pin
        // unbounded text. Folding an overlong key must keep
        // distinct subjects distinct — truncating it would
        // falsely dedup two subjects sharing a prefix when
        // their messages also match — while an exact repeat
        // still dedups and the kind still groups for the
        // per-kind cap.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let subject = "x".repeat(100_000);
        let key_a = format!("unmatchable-pattern:{subject}tail-a");
        let key_b = format!("unmatchable-pattern:{subject}tail-b");
        assert!(stash_pending_into(&slot, &key_a, "boom"));
        assert!(!stash_pending_into(&slot, &key_a, "boom"));
        assert!(stash_pending_into(&slot, &key_b, "boom"));
        // A key with no `:` is its own kind; an overlong one
        // folds too, and distinct ones stay distinct.
        assert!(stash_pending_into(
            &slot,
            &format!("{subject}kind-a"),
            "boom"
        ));
        assert!(stash_pending_into(
            &slot,
            &format!("{subject}kind-b"),
            "boom"
        ));
        let slot_guard = slot.lock().unwrap();
        let pending = &slot_guard.pending;
        assert_eq!(
            pending.len(),
            4,
            "pending keys: {:?}",
            pending.iter().map(|(k, _)| k.len()).collect::<Vec<_>>()
        );
        assert!(
            pending.iter().all(|(k, _)| k.chars().count() <= 256),
            "stored key lengths: {:?}",
            pending
                .iter()
                .map(|(k, _)| k.chars().count())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            pending
                .iter()
                .filter(|(k, _)| pending_warning_kind(k) == "unmatchable-pattern")
                .count(),
            2,
            "kind preserved for the per-kind cap: {pending:?}"
        );
    }

    #[test]
    fn pending_warning_forget_matches_bounded_key() {
        // A re-arm names the raw key; it must still drop the
        // stashed copy and retain only the bounded form, so
        // the drain's gate re-arm matches the drained claim.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let key = format!("unmatchable-pattern:{}", "x".repeat(100_000));
        assert!(stash_pending_into(&slot, &key, "boom"));
        forget_pending_warning_key_into(&slot, &key);
        assert!(slot.lock().unwrap().pending.is_empty());
        {
            let stash = slot.lock().unwrap();
            assert_eq!(stash.forgets.len(), 1);
            assert!(
                stash.forgets[0].chars().count() <= 256,
                "stored {} chars",
                stash.forgets[0].chars().count()
            );
        }
        assert!(stash_pending_into(&slot, &key, "boom"));
    }

    #[test]
    fn pending_and_direct_warning_keys_match_when_overlong() {
        // The pending stash folds an overlong key before the
        // drain claims it in the host gate; a direct queue or
        // re-arm naming the same raw key must land on that
        // same gate identity, or the warning dialogs twice
        // and a re-arm on one surface never clears the other.
        let host = LinuxHost::new();
        let key = format!("unmatchable-pattern:{}", "x".repeat(1000));
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let drain_stash = |host: &LinuxHost| {
            let pending = std::mem::take(&mut slot.lock().unwrap().pending);
            host.queue_pending_backend_warnings(pending);
        };
        // Direct first, pending drain second: one dialog.
        host.warn_backend(&key, "boom".to_string());
        assert!(stash_pending_into(&slot, &key, "boom"));
        drain_stash(&host);
        assert_eq!(drain_warnings(&host), vec!["boom"]);
        // A direct re-arm clears the claim, so a recurrence
        // arriving via the pending stash dialogs again.
        host.forget_warning_keys(&[&key]);
        assert!(stash_pending_into(&slot, &key, "boom"));
        drain_stash(&host);
        assert_eq!(
            drain_warnings(&host),
            vec!["boom (occurrence 2 in this session)"]
        );
        // A pending re-arm (applied at drain as a gate
        // forget of the retained key) clears the claim for a
        // direct recurrence.
        forget_pending_warning_key_into(&slot, &key);
        for retained in slot.lock().unwrap().forgets.clone().iter() {
            host.forget_warning_keys(&[retained]);
        }
        host.warn_backend(&key, "boom".to_string());
        assert_eq!(
            drain_warnings(&host),
            vec!["boom (occurrence 3 in this session)"]
        );
        // The trait re-arm surfaces name the raw key too.
        host.forget_backend_warning(&key, "boom");
        host.warn_backend(&key, "boom".to_string());
        assert_eq!(
            drain_warnings(&host),
            vec!["boom (occurrence 4 in this session)"]
        );
        host.forget_backend_warning_key(&key);
        assert!(stash_pending_into(&slot, &key, "boom"));
        drain_stash(&host);
        assert_eq!(
            drain_warnings(&host),
            vec!["boom (occurrence 5 in this session)"]
        );
    }

    #[test]
    fn pending_and_direct_warning_messages_match_when_overlong() {
        // The pending stash bounds a stored message, while a
        // direct queue claims the full message in the host
        // gate: the same overlong warning arriving on both
        // surfaces must be one gate identity, or it dialogs
        // twice and an exact re-arm naming the full message
        // never clears the drained claim. Subjects differing
        // only past the bound stay distinct (the gate keys on
        // the raw message, not the rendered line), and a
        // whitespace-only rewording stays the same warning,
        // as the gate's identity collapses whitespace.
        let host = LinuxHost::new();
        let key = "open-file-failed";
        let long_a = format!("could not open /tmp/{} tail-a", "x".repeat(2000));
        let long_b = format!("could not open /tmp/{} tail-b", "x".repeat(2000));
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let drain_stash = |host: &LinuxHost| {
            let pending = std::mem::take(&mut slot.lock().unwrap().pending);
            host.queue_pending_backend_warnings(pending);
        };
        // Direct first, pending drain second: one dialog.
        host.warn_backend(key, long_a.clone());
        assert!(stash_pending_into(&slot, key, &long_a));
        drain_stash(&host);
        assert_eq!(drain_warnings(&host).len(), 1);
        // A whitespace-only rewording is the same warning on
        // either surface.
        let long_a_spaced = format!("  could not open /tmp/{}  tail-a  ", "x".repeat(2000));
        host.warn_backend(key, long_a_spaced.clone());
        assert!(stash_pending_into(&slot, key, &long_a_spaced));
        drain_stash(&host);
        assert!(drain_warnings(&host).is_empty());
        // An exact re-arm naming the full message clears the
        // claim, so a recurrence via the pending stash
        // dialogs again as occurrence 2.
        host.forget_backend_warning(key, &long_a);
        assert!(stash_pending_into(&slot, key, &long_a));
        drain_stash(&host);
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("occurrence 2 in this session"),
            "warnings: {warnings:?}"
        );
        // A subject differing only past the bound is a
        // distinct warning via the stash, and its direct
        // repeat then dedups against the drained claim.
        assert!(stash_pending_into(&slot, key, &long_b));
        drain_stash(&host);
        assert_eq!(drain_warnings(&host).len(), 1);
        host.warn_backend(key, long_b);
        assert!(drain_warnings(&host).is_empty());
    }

    #[test]
    fn block_warning_latch_bounds_retained_identity() {
        // The block-input latch retained `kind\0msg` verbatim
        // with no count cap: the same unbounded-retention
        // shape as the pending stash, for both length and
        // distinct subjects. Past the tracking cap a new
        // warning still claims (logs) but is not retained, so
        // its repeat logs again — the gate's tracking rule.
        let warned: Mutex<Option<BlockWarningLatch>> = Mutex::new(None);
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        let long_msg = "x".repeat(100_000);
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            &long_msg
        ));
        assert!(!warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            &long_msg
        ));
        for i in 0..600 {
            assert!(warn_block_once_into(
                &warned,
                &pending,
                &format!("kind-{i}"),
                "boom"
            ));
        }
        {
            let set = warned.lock().unwrap();
            let set = set.as_ref().unwrap();
            assert_eq!(set.len(), 512, "latched identities are hash pairs, capped");
        }
        // A retained identity stays latched; one past the cap
        // was not retained, so its repeat claims again.
        assert!(!warn_block_once_into(&warned, &pending, "kind-0", "boom"));
        assert!(warn_block_once_into(&warned, &pending, "kind-599", "boom"));
    }

    #[test]
    fn block_grab_death_warns_only_when_unexpected() {
        // Deliberate release (pause/stop/finish/drop) and a closed
        // request channel (spawn abandonment / release timeout)
        // must stay silent; losing the X connection mid-playback
        // releases every grab server-side while playback believes
        // input blocked, so it warns once and stashes for the GUI.
        assert!(!block_exit_warns_grab_lost(BlockLoopExit::Released));
        assert!(!block_exit_warns_grab_lost(BlockLoopExit::HostGone));
        assert!(block_exit_warns_grab_lost(BlockLoopExit::ConnectionLost));

        let warned: Mutex<Option<BlockWarningLatch>> = Mutex::new(None);
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-grab-lost",
            BLOCK_INPUT_GRAB_LOST_WARNING,
        ));
        assert!(!warn_block_once_into(
            &warned,
            &pending,
            "block-input-grab-lost",
            BLOCK_INPUT_GRAB_LOST_WARNING,
        ));
        let pending_guard = pending.lock().unwrap();
        let pending = &pending_guard.pending;
        assert_eq!(pending.len(), 1, "pending: {pending:?}");
        assert_eq!(pending[0].0, "block-input-grab-lost");
        assert!(pending[0].1.contains("no longer blocked"), "{pending:?}");
        assert!(!pending[0].1.starts_with("openrecorder:"), "{pending:?}");
    }

    #[test]
    fn block_true_respawns_after_grab_thread_death() {
        // A live client is an idempotent no-op success; a client
        // whose thread died holds no grabs, so block(true) must
        // spawn fresh instead of pretend-blocking.
        assert_eq!(
            block_true_action(true, true),
            BlockTrueAction::AlreadyBlocked
        );
        assert_eq!(block_true_action(true, false), BlockTrueAction::Spawn);
        assert_eq!(block_true_action(false, false), BlockTrueAction::Spawn);
    }

    #[test]
    fn block_release_failure_retains_client_for_retry() {
        // A grab thread that does not answer the ungrab request
        // in time: the release reports failure and the client
        // stays usable, so the next `block_input(false)` retries
        // through it instead of finding an emptied slot and
        // claiming success while devices may still be grabbed.
        let (tx, rx) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<bool>>();
        let join = std::thread::spawn(move || {
            // First request: wedged past the caller's timeout,
            // then dropped unanswered.
            let first = rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(first);
            // The retry queues behind it and is answered.
            if let Ok(reply) = rx.recv() {
                let _ = reply.send(true);
            }
        });
        let mut client = BlockClient {
            tx,
            join: Some(join),
        };
        assert!(!client.release_with_timeout(std::time::Duration::from_millis(50)));
        assert!(client.is_alive(), "failed release must retain the client");
        assert!(client.release_with_timeout(std::time::Duration::from_secs(5)));
        assert!(!client.is_alive());

        // A flush failure still confirms once the thread exits:
        // dropping its connection releases the grabs server-side.
        let (tx, rx) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<bool>>();
        let join = std::thread::spawn(move || {
            if let Ok(reply) = rx.recv() {
                let _ = reply.send(false);
            }
        });
        let mut client = BlockClient {
            tx,
            join: Some(join),
        };
        assert!(client.release_with_timeout(std::time::Duration::from_secs(5)));
    }

    #[test]
    fn block_release_confirmed_reply_does_not_join_wedged_teardown() {
        // The ungrab flush already replied `true`, so input is
        // confirmed unblocked; a teardown that then wedges must
        // not hang cleanup on an unbounded join. The thread is
        // detached after the grace and still runs to completion.
        let (tx, rx) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<bool>>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let join = std::thread::spawn(move || {
            if let Ok(reply) = rx.recv() {
                let _ = reply.send(true);
            }
            std::thread::sleep(std::time::Duration::from_millis(800));
            let _ = done_tx.send(());
        });
        let mut client = BlockClient {
            tx,
            join: Some(join),
        };
        let started = std::time::Instant::now();
        assert!(client.release_with_timeout(std::time::Duration::from_secs(5)));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "confirmed release joined the wedged teardown: {:?}",
            started.elapsed()
        );
        assert!(!client.is_alive(), "join handle must be taken/detached");
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("detached thread still completes");
    }

    #[test]
    fn join_bounded_detaches_wedged_thread_and_joins_finished() {
        // Spawn abandonment relies on this: a setup wedged in a
        // blocking X reply must not hang `block_input(true)`
        // past its timeout, while a finished thread joins at
        // once.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let wedged = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(800));
            let _ = done_tx.send(());
        });
        let started = std::time::Instant::now();
        join_bounded(wedged, BLOCK_JOIN_GRACE);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "join_bounded waited on a wedged thread: {:?}",
            started.elapsed()
        );
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("detached thread still completes");

        let finished = std::thread::spawn(|| {});
        while !finished.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let started = std::time::Instant::now();
        join_bounded(finished, BLOCK_JOIN_GRACE);
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn hierarchy_revoke_and_prune_forget_dead_grab_ids() {
        // SLAVE_REMOVED / DEVICE_DISABLED revoke the grab;
        // attach/detach/enable do not.
        assert!(hierarchy_revokes_grab(1 << 3));
        assert!(hierarchy_revokes_grab(1 << 7));
        assert!(hierarchy_revokes_grab((1 << 6) | (1 << 7)));
        assert!(!hierarchy_revokes_grab(1 << 2)); // SLAVE_ADDED
        assert!(!hierarchy_revokes_grab((1 << 4) | (1 << 5))); // attach/detach
        assert!(!hierarchy_revokes_grab(1 << 6)); // DEVICE_ENABLED
                                                  // Pruning forgets ids no longer present-and-blockable so
                                                  // a re-enabled / id-reused device is re-grabbed.
        let mut grabbed = vec![10u16, 11, 12];
        prune_grabbed(&mut grabbed, &[10, 12, 13]);
        assert_eq!(grabbed, vec![10, 12]);
    }

    #[test]
    fn wait_hang_degradations_queue_gui_warning_once() {
        // WAIT FOR USER (any-input) and WAIT FOR WINDOW (appear) with
        // timeout 0 hang forever when the backend cannot watch input /
        // enumerate windows (Wayland-native, headless): the strip only
        // shows "Waiting for user..."/"Playing...", so the degradation
        // must reach the GUI warning queue, not just stderr — once per
        // kind, however often the wait polls.
        if std::env::var_os("DISPLAY").is_some() {
            return; // real X11 desktop: both paths work, nothing to warn
        }
        let host = LinuxHost::new();
        assert!(host.watch_any_input(Box::new(|| {})).is_none());
        assert!(host.watch_any_input(Box::new(|| {})).is_none());
        assert!(!host.window_exists("anything", false));
        assert!(!host.window_exists("anything", false));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert!(
            warnings.iter().any(|w| w.contains("WAIT FOR USER")),
            "warnings: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("WAIT FOR WINDOW")),
            "warnings: {warnings:?}"
        );
        // Drained + deduped: polling again queues nothing new.
        assert!(!host.window_exists("anything", false));
        assert!(drain_warnings(&host).is_empty());
    }

    /// X11 connected but atom interning failed (`atoms: None`):
    /// window enumeration/ops are unavailable, which must warn
    /// like the no-X11 session instead of looking exactly like
    /// "window not found" / an empty desktop. `xvfb-run -a cargo
    /// test -p openrecorder-engine --lib -- --ignored --exact
    /// backends::linux::tests::window_ops_without_atoms_warn_unavailable_not_not_found`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn window_ops_without_atoms_warn_unavailable_not_not_found() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let host = LinuxHost::new();
        *host.x11.lock().unwrap() = Some(Some(X11Capture {
            conn,
            screen_num,
            atoms: None,
            xfixes: false,
        }));
        host.close_window_by_title("anything", false);
        host.switch_to_window_by_title("anything", false);
        host.set_window_rect_by_title("anything", false, 0, Some(Rect::new(0, 0, 10, 10)));
        assert!(!host.window_exists("anything", false));
        assert_eq!(host.foreground_window_title(), None);
        assert!(host.window_titles().is_empty());
        let warnings = drain_warnings(&host);
        assert!(
            warnings.iter().any(|w| w.contains("window operations")),
            "warnings: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("window title lookup")),
            "warnings: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("window list")),
            "warnings: {warnings:?}"
        );
    }

    /// Enumeration failure under a real X server: corrupting
    /// the client-list atoms makes both root list reads fail
    /// (BadAtom) while the `query_tree` fallback still finds
    /// the window. The picker keeps the fallback titles plus a
    /// warn-once, a match counts with a warn-once naming the
    /// caption, no-match is the lookup throw, CLOSE still runs
    /// on the match with the partial warning, the MOVE probe
    /// warns, and a clean enumeration re-arms each warning. A
    /// corrupted `_NET_ACTIVE_WINDOW` likewise surfaces
    /// through the foreground title instead of a silent
    /// not-in-focus. `xvfb-run -a cargo test
    /// -p openrecorder-engine --lib -- --ignored --exact
    /// backends::linux::tests::linux_window_enumeration_failure_surfaces_under_xvfb`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_window_enumeration_failure_surfaces_under_xvfb() {
        use x11rb::protocol::xproto::{CreateWindowAux, PropMode, WindowClass};
        use x11rb::protocol::Event;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let alpha = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            alpha,
            root,
            10,
            10,
            100,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
        conn.change_property(
            PropMode::REPLACE,
            alpha,
            u32::from(AtomEnum::WM_NAME),
            u32::from(AtomEnum::STRING),
            8,
            12,
            b"Alpha Window",
        )
        .unwrap();
        conn.map_window(alpha).unwrap();
        conn.set_input_focus(InputFocus::PARENT, alpha, x11rb::CURRENT_TIME)
            .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();

        let (host_conn, host_screen) = x11rb::connect(None).unwrap();
        let real_atoms = intern_atoms(&host_conn).expect("intern atoms");
        let host = LinuxHost::new();
        *host.x11.lock().unwrap() = Some(Some(X11Capture {
            conn: host_conn,
            screen_num: host_screen,
            atoms: Some(real_atoms),
            xfixes: false,
        }));
        let set_atoms = |f: &dyn Fn(&mut Atoms)| {
            let mut slot = host.x11.lock().unwrap();
            let capture = slot.as_mut().unwrap().as_mut().unwrap();
            f(capture.atoms.as_mut().unwrap());
        };
        let corrupt_lists = |atoms: &mut Atoms| {
            atoms.net_client_list_stacking = u32::MAX;
            atoms.net_client_list = u32::MAX;
        };
        let restore_lists = |atoms: &mut Atoms| {
            atoms.net_client_list_stacking = real_atoms.net_client_list_stacking;
            atoms.net_client_list = real_atoms.net_client_list;
        };
        let _ = drain_warnings(&host);

        // Picker: fallback titles kept, warn-once incomplete.
        set_atoms(&corrupt_lists);
        let titles = host.window_titles();
        assert!(titles.iter().any(|t| t == "Alpha Window"), "{titles:?}");
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("may be incomplete"), "{warnings:?}");
        assert!(warnings[0].contains("_NET_CLIENT_LIST"), "{warnings:?}");

        // Match counts with a warn-once naming the caption;
        // repeats in the same episode stay deduplicated.
        assert!(host.window_exists_for_playback("Alpha Window", false));
        assert!(host.window_exists_for_playback("Alpha Window", false));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("\"Alpha Window\""), "{warnings:?}");
        assert!(warnings[0].contains("may have been missed"), "{warnings:?}");

        // No match plus failure: the lookup throw, not false.
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.window_exists("No Such Window", false)
        }));
        let msg = panic
            .unwrap_err()
            .downcast::<String>()
            .map(|s| *s)
            .unwrap_or_default();
        assert!(msg.contains("\"No Such Window\""), "{msg}");
        assert!(msg.contains("not a \"window not found\""), "{msg}");

        // MOVE probe: fields fill from the match, with warning.
        assert_eq!(
            host.window_info_by_title("Alpha Window"),
            Some((0, Rect::new(10, 10, 110, 60)))
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("may have been missed"), "{warnings:?}");

        // CLOSE still runs on the pre-failure match, with the
        // partial-enumeration warning.
        host.close_window_by_title("Alpha Window", false);
        let mut closed = false;
        for _ in 0..200 {
            match conn.poll_for_event().unwrap() {
                Some(Event::ClientMessage(e)) if e.window == alpha => {
                    closed = true;
                    break;
                }
                Some(_) => continue,
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        assert!(closed, "WM_DELETE_WINDOW not received");
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("ran on a matching window"),
            "{warnings:?}"
        );

        // Clean enumeration re-arms: no warnings while clean,
        // and the next failure warns again on each surface.
        set_atoms(&restore_lists);
        assert!(host.window_titles().iter().any(|t| t == "Alpha Window"));
        assert!(host.window_exists_for_playback("Alpha Window", false));
        assert!(drain_warnings(&host).is_empty());
        set_atoms(&corrupt_lists);
        assert!(host.window_titles().iter().any(|t| t == "Alpha Window"));
        assert!(host.window_exists_for_playback("Alpha Window", false));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");

        // Foreground: a failed _NET_ACTIVE_WINDOW read falls
        // back to input focus but warns; clean re-arms.
        set_atoms(&restore_lists);
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = u32::MAX);
        assert_eq!(
            host.foreground_window_title().as_deref(),
            Some("Alpha Window")
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("could not be fully determined"),
            "{warnings:?}"
        );
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = real_atoms.net_active_window);
        assert_eq!(
            host.foreground_window_title().as_deref(),
            Some("Alpha Window")
        );
        assert!(drain_warnings(&host).is_empty());
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = u32::MAX);
        assert_eq!(
            host.foreground_window_title().as_deref(),
            Some("Alpha Window")
        );
        assert_eq!(drain_warnings(&host).len(), 1);

        conn.destroy_window(alpha).unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
    }

    /// Routing/probe/foreground read failures under a real X
    /// server: corrupting the atoms behind WM detection, the
    /// MOVE probe's state/frame-extents reads, and the
    /// foreground determination must warn once (and re-arm
    /// after a clean read) instead of silently falling back,
    /// defaulting the dialog fields, or reporting a rect from
    /// a window that may not be foreground. A foreground that
    /// cannot be determined at all is the strict rect's
    /// `Some(None)` (no relative move), never the clean
    /// no-foreground `None` (absolute move). `xvfb-run -a cargo
    /// test -p openrecorder-engine --lib -- --ignored --exact
    /// backends::linux::tests::linux_window_routing_probe_foreground_failures_surface_under_xvfb`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_window_routing_probe_foreground_failures_surface_under_xvfb() {
        use x11rb::protocol::xproto::{
            ChangeWindowAttributesAux, CreateWindowAux, PropMode, WindowClass,
        };
        use x11rb::protocol::Event;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let atom = |name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let make_window = |x: i16, y: i16, w: u16, h: u16| {
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap();
            conn.map_window(window).unwrap();
            window
        };
        let set_prop32 = |window: u32, name: &str, values: &[u32]| {
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
            conn.change_property(
                PropMode::REPLACE,
                window,
                atom(name),
                u32::from(AtomEnum::CARDINAL),
                32,
                values.len() as u32,
                &bytes,
            )
            .unwrap();
        };
        let sync = || {
            conn.get_input_focus().unwrap().reply().unwrap();
        };
        let next_client_message = || {
            for _ in 0..200 {
                match conn.poll_for_event().unwrap() {
                    Some(Event::ClientMessage(e)) => return e,
                    Some(_) => continue,
                    None => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
            panic!("no client message received");
        };

        let alpha = make_window(10, 10, 100, 50);
        conn.change_property(
            PropMode::REPLACE,
            alpha,
            u32::from(AtomEnum::WM_NAME),
            u32::from(AtomEnum::STRING),
            8,
            12,
            b"Alpha Window",
        )
        .unwrap();
        set_prop32(alpha, "_NET_FRAME_EXTENTS", &[5, 5, 5, 5]);
        conn.set_input_focus(InputFocus::PARENT, alpha, x11rb::CURRENT_TIME)
            .unwrap();
        sync();

        let (host_conn, host_screen) = x11rb::connect(None).unwrap();
        let real_atoms = intern_atoms(&host_conn).expect("intern atoms");
        let host = LinuxHost::new();
        *host.x11.lock().unwrap() = Some(Some(X11Capture {
            conn: host_conn,
            screen_num: host_screen,
            atoms: Some(real_atoms),
            xfixes: false,
        }));
        let set_atoms = |f: &dyn Fn(&mut Atoms)| {
            let mut slot = host.x11.lock().unwrap();
            let capture = slot.as_mut().unwrap().as_mut().unwrap();
            f(capture.atoms.as_mut().unwrap());
        };
        let _ = drain_warnings(&host);
        let framed = Rect::new(5, 5, 115, 65);
        let client = Rect::new(10, 10, 110, 60);

        // Foreground rect/special, clean: frame-inclusive rect.
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert_eq!(host.foreground_window_rect_strict(), Some(Some(framed)));
        assert!(!host.is_foreground_window_special());
        assert!(drain_warnings(&host).is_empty());

        // Failed active-window read: the focus fallback rect
        // still counts, with a warn-once; repeats dedup.
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = u32::MAX);
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("foreground"), "{warnings:?}");
        assert!(warnings[0].contains("_NET_ACTIVE_WINDOW"), "{warnings:?}");
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert_eq!(host.foreground_window_rect_strict(), Some(Some(framed)));
        assert!(drain_warnings(&host).is_empty());
        assert!(!host.is_foreground_window_special());
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("_NET_ACTIVE_WINDOW"), "{warnings:?}");

        // Clean no-foreground re-arms both surfaces.
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = real_atoms.net_active_window);
        conn.set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME)
            .unwrap();
        sync();
        assert_eq!(host.get_foreground_window_rect(), None);
        assert_eq!(host.foreground_window_rect_strict(), None);
        assert!(host.is_foreground_window_special());
        assert!(drain_warnings(&host).is_empty());

        // Foreground undeterminable: strict is Some(None) (the
        // relative move must not happen), not the clean None
        // that moves absolutely; both surfaces warn once.
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = u32::MAX);
        assert_eq!(host.foreground_window_rect_strict(), Some(None));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(host.get_foreground_window_rect(), None);
        assert!(drain_warnings(&host).is_empty());
        assert!(host.is_foreground_window_special());
        assert_eq!(drain_warnings(&host).len(), 1);
        set_atoms(&|atoms: &mut Atoms| atoms.net_active_window = real_atoms.net_active_window);
        conn.set_input_focus(InputFocus::PARENT, alpha, x11rb::CURRENT_TIME)
            .unwrap();
        sync();
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert!(!host.is_foreground_window_special());
        assert!(drain_warnings(&host).is_empty());

        // Failed frame-extents read: client rect only, warned.
        set_atoms(&|atoms: &mut Atoms| atoms.net_frame_extents = u32::MAX);
        assert_eq!(host.get_foreground_window_rect(), Some(client));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("_NET_FRAME_EXTENTS"), "{warnings:?}");
        set_atoms(&|atoms: &mut Atoms| atoms.net_frame_extents = real_atoms.net_frame_extents);
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert!(drain_warnings(&host).is_empty());

        // MOVE probe: clean, then state reads failing (fields
        // default to Normal, warned naming the caption),
        // re-arm on clean, then frame-extents failing (client
        // rect only, warned).
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, framed)));
        assert!(drain_warnings(&host).is_empty());
        set_atoms(&|atoms: &mut Atoms| {
            atoms.net_wm_state = u32::MAX;
            atoms.wm_state = u32::MAX;
        });
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, framed)));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("\"Alpha Window\""), "{warnings:?}");
        assert!(warnings[0].contains("_NET_WM_STATE"), "{warnings:?}");
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, framed)));
        assert!(drain_warnings(&host).is_empty());
        set_atoms(&|atoms: &mut Atoms| {
            atoms.net_wm_state = real_atoms.net_wm_state;
            atoms.wm_state = real_atoms.wm_state;
        });
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, framed)));
        assert!(drain_warnings(&host).is_empty());
        set_atoms(&|atoms: &mut Atoms| atoms.net_frame_extents = u32::MAX);
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, client)));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("_NET_FRAME_EXTENTS"), "{warnings:?}");
        set_atoms(&|atoms: &mut Atoms| atoms.net_frame_extents = real_atoms.net_frame_extents);
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, framed)));
        assert!(drain_warnings(&host).is_empty());

        // WM routing: simulate an EWMH WM, then corrupt the
        // detection atom — ops fall back to direct X11 (the
        // close reaches the window as WM_DELETE_WINDOW instead
        // of _NET_CLOSE_WINDOW to the WM) with a warn-once; a
        // clean WM-routed op re-arms.
        let wm_check = make_window(0, 0, 1, 1);
        set_prop32(wm_check, "_NET_SUPPORTING_WM_CHECK", &[wm_check]);
        set_prop32(root, "_NET_SUPPORTING_WM_CHECK", &[wm_check]);
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap();
        sync();
        host.close_window_by_title("Alpha Window", false);
        let msg = next_client_message();
        assert_eq!((msg.window, msg.type_), (alpha, atom("_NET_CLOSE_WINDOW")));
        assert!(drain_warnings(&host).is_empty());

        set_atoms(&|atoms: &mut Atoms| atoms.net_supporting_wm_check = u32::MAX);
        host.close_window_by_title("Alpha Window", false);
        let msg = next_client_message();
        assert_eq!(msg.type_, atom("WM_PROTOCOLS"));
        assert_eq!(msg.data.as_data32()[0], atom("WM_DELETE_WINDOW"));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("whether a window manager is running could not be determined"),
            "{warnings:?}"
        );
        host.close_window_by_title("Alpha Window", false);
        let _ = next_client_message();
        assert!(drain_warnings(&host).is_empty());

        set_atoms(&|atoms: &mut Atoms| {
            atoms.net_supporting_wm_check = real_atoms.net_supporting_wm_check
        });
        host.switch_to_window_by_title("Alpha Window", false);
        let msg = next_client_message();
        assert_eq!((msg.window, msg.type_), (alpha, atom("_NET_ACTIVE_WINDOW")));
        assert!(drain_warnings(&host).is_empty());

        // MOVE with detection failing: both legs fall back
        // under one warning. The fallback ConfigureWindow is
        // redirected to this connection (it selected
        // SubstructureRedirect as the simulated WM), exactly
        // how a real WM intercepts it — honour the request
        // like one, then the window really has moved.
        set_atoms(&|atoms: &mut Atoms| atoms.net_supporting_wm_check = u32::MAX);
        host.set_window_rect_by_title("Alpha Window", false, 0, Some(Rect::new(20, 20, 120, 70)));
        sync();
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("whether a window manager is running could not be determined"),
            "{warnings:?}"
        );
        let mut configure = None;
        for _ in 0..200 {
            match conn.poll_for_event().unwrap() {
                Some(Event::ConfigureRequest(e)) if e.window == alpha => {
                    configure = Some(e);
                    break;
                }
                Some(_) => continue,
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        let configure = configure.expect("fallback ConfigureWindow not redirected");
        assert_eq!(
            (configure.x, configure.y, configure.width, configure.height),
            (20, 20, 100, 50)
        );
        conn.configure_window(
            alpha,
            &ConfigureWindowAux::new().x(20).y(20).width(100).height(50),
        )
        .unwrap();
        sync();
        assert_eq!(
            host.window_info_by_title("Alpha Window"),
            Some((0, Rect::new(15, 15, 125, 75)))
        );
        set_atoms(&|atoms: &mut Atoms| {
            atoms.net_supporting_wm_check = real_atoms.net_supporting_wm_check
        });
        host.set_window_rect_by_title("Alpha Window", false, 0, Some(client));
        // Normal-state leg sends two _NET_WM_STATE removes first.
        let _ = next_client_message();
        let _ = next_client_message();
        let msg = next_client_message();
        assert_eq!(msg.type_, atom("_NET_MOVERESIZE_WINDOW"));
        assert!(drain_warnings(&host).is_empty());

        conn.delete_property(root, atom("_NET_SUPPORTING_WM_CHECK"))
            .unwrap();
        conn.destroy_window(wm_check).unwrap();
        conn.destroy_window(alpha).unwrap();
        sync();
    }

    /// Geometry reads against a window that died after it was
    /// matched (the MOVE probe / foreground-rect disappeared
    /// leg) and a present-but-malformed `_NET_FRAME_EXTENTS`,
    /// under a real X server. `GetGeometry` on a dead window
    /// fails with `BadDrawable`, not `BadWindow`: that is the
    /// window being gone, not a geometry failure, so it must
    /// read as disappeared (probe fields zeroed with the
    /// disappeared warning, strict foreground rect withheld
    /// cleanly) instead of a could-not-read failure. A
    /// frame-extents property that is present but unusable
    /// (too few values, wrong format) must likewise warn once
    /// instead of silently returning the frame-less client
    /// rect, and re-arm after a clean read. A window that is
    /// simply absent from the probe stays a clean not-found.
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux::tests::linux_window_geometry_dead_and_malformed_extents_under_xvfb`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_window_geometry_dead_and_malformed_extents_under_xvfb() {
        use x11rb::protocol::xproto::{CreateWindowAux, PropMode, WindowClass};
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let atom = |name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let make_window = |x: i16, y: i16, w: u16, h: u16| {
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap();
            conn.map_window(window).unwrap();
            window
        };
        let sync = || {
            conn.get_input_focus().unwrap().reply().unwrap();
        };

        let alpha = make_window(10, 10, 100, 50);
        conn.change_property(
            PropMode::REPLACE,
            alpha,
            u32::from(AtomEnum::WM_NAME),
            u32::from(AtomEnum::STRING),
            8,
            12,
            b"Alpha Window",
        )
        .unwrap();
        let set_alpha_extents = |values: &[u32]| {
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
            conn.change_property(
                PropMode::REPLACE,
                alpha,
                atom("_NET_FRAME_EXTENTS"),
                u32::from(AtomEnum::CARDINAL),
                32,
                values.len() as u32,
                &bytes,
            )
            .unwrap();
        };
        set_alpha_extents(&[5, 5, 5, 5]);
        conn.set_input_focus(InputFocus::PARENT, alpha, x11rb::CURRENT_TIME)
            .unwrap();
        sync();

        let (host_conn, host_screen) = x11rb::connect(None).unwrap();
        let real_atoms = intern_atoms(&host_conn).expect("intern atoms");
        let host = LinuxHost::new();
        *host.x11.lock().unwrap() = Some(Some(X11Capture {
            conn: host_conn,
            screen_num: host_screen,
            atoms: Some(real_atoms),
            xfixes: false,
        }));
        let _ = drain_warnings(&host);
        let framed = Rect::new(5, 5, 115, 65);
        let client = Rect::new(10, 10, 110, 60);
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert!(drain_warnings(&host).is_empty());

        // Present but too few values: frame-less rect, warned
        // once on the foreground surface (repeats dedup) and
        // once naming the caption on the probe surface.
        set_alpha_extents(&[5, 5]);
        sync();
        assert_eq!(host.get_foreground_window_rect(), Some(client));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("_NET_FRAME_EXTENTS"), "{warnings:?}");
        assert_eq!(host.foreground_window_rect_strict(), Some(Some(client)));
        assert!(drain_warnings(&host).is_empty());
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, client)));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("\"Alpha Window\""), "{warnings:?}");
        assert!(warnings[0].contains("_NET_FRAME_EXTENTS"), "{warnings:?}");

        // Clean extents re-arm both surfaces.
        set_alpha_extents(&[5, 5, 5, 5]);
        sync();
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert_eq!(host.window_info_by_title("Alpha Window"), Some((0, framed)));
        assert!(drain_warnings(&host).is_empty());

        // Present but wrong format: same malformed warning.
        conn.change_property(
            PropMode::REPLACE,
            alpha,
            atom("_NET_FRAME_EXTENTS"),
            u32::from(AtomEnum::CARDINAL),
            8,
            20,
            &[5u8; 20],
        )
        .unwrap();
        sync();
        assert_eq!(host.get_foreground_window_rect(), Some(client));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("_NET_FRAME_EXTENTS"), "{warnings:?}");
        set_alpha_extents(&[5, 5, 5, 5]);
        sync();
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert!(drain_warnings(&host).is_empty());

        // Dead window geometry: disappeared, not a failure.
        // The state leg likewise stays a clean Normal (the
        // probe's disappeared warning carries the news).
        let beta = make_window(200, 10, 40, 40);
        sync();
        conn.destroy_window(beta).unwrap();
        sync();
        let x = connect_x11().expect("connect to Xvfb");
        assert_eq!(x.rect_of_checked(beta), Ok(None));
        assert_eq!(x.rect_of_checked(0x00ff_ffff), Ok(None));
        assert_eq!(x.state_of_checked(beta), (0, None));

        // A stale active-window property naming the dead
        // window falls back to the real focus cleanly.
        let bytes: Vec<u8> = [beta].iter().flat_map(|v| v.to_ne_bytes()).collect();
        conn.change_property(
            PropMode::REPLACE,
            root,
            atom("_NET_ACTIVE_WINDOW"),
            u32::from(AtomEnum::CARDINAL),
            32,
            1,
            &bytes,
        )
        .unwrap();
        sync();
        assert_eq!(host.get_foreground_window_rect(), Some(framed));
        assert!(drain_warnings(&host).is_empty());
        conn.delete_property(root, atom("_NET_ACTIVE_WINDOW"))
            .unwrap();

        // Absent from the probe: clean not-found, no warning.
        conn.set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME)
            .unwrap();
        conn.destroy_window(alpha).unwrap();
        sync();
        assert_eq!(host.window_info_by_title("Alpha Window"), None);
        assert!(drain_warnings(&host).is_empty());
    }

    /// A window on a different X screen than the connection's
    /// screen: `TranslateCoordinates` to this screen's root
    /// replies `same_screen = false` with coordinates that are
    /// not in this root's space, so the rect must surface as a
    /// failure instead of silently anchoring foreground-
    /// relative moves/searches (or the MOVE probe) to bogus
    /// coordinates. The foreground route is reachable in
    /// practice: input focus can sit on another screen while
    /// this connection's screen is the one capture/injection
    /// operate on. Same-screen rects stay exact, the strict
    /// foreground rect is withheld with one warning, repeats
    /// dedup, and a clean same-screen read re-arms.
    /// `xvfb-run -a -s "-screen 0 800x600x24 -screen 1
    /// 640x480x24" cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux::tests::linux_window_geometry_other_screen_under_xvfb`
    #[test]
    #[ignore = "needs a two-screen X11 DISPLAY (xvfb-run -s)"]
    fn linux_window_geometry_other_screen_under_xvfb() {
        use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, _screen_num) = x11rb::connect(None).unwrap();
        let roots: Vec<u32> = conn.setup().roots.iter().map(|s| s.root).collect();
        assert!(
            roots.len() >= 2,
            "needs two X screens, got {}: run under xvfb-run -a -s \
             \"-screen 0 800x600x24 -screen 1 640x480x24\"",
            roots.len()
        );
        let make_window = |parent: u32, x: i16, y: i16| {
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                parent,
                x,
                y,
                100,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap();
            conn.map_window(window).unwrap();
            window
        };
        let sync = || {
            conn.get_input_focus().unwrap().reply().unwrap();
        };
        let same = make_window(roots[0], 10, 10);
        let other = make_window(roots[1], 30, 40);
        sync();

        let (host_conn, _host_screen) = x11rb::connect(None).unwrap();
        let real_atoms = intern_atoms(&host_conn).expect("intern atoms");
        let x = X11Capture {
            conn: host_conn,
            screen_num: 0,
            atoms: Some(real_atoms),
            xfixes: false,
        };
        // Same screen: exact client rect, no failure.
        assert_eq!(
            x.rect_of_checked(same),
            Ok(Some((Rect::new(10, 10, 110, 60), None)))
        );
        // Other screen: a failure naming the cause, never a
        // rect built from the meaningless translated coords,
        // and not the dead-window `Ok(None)` either — the
        // window is alive, its position is just not in this
        // screen's coordinate space.
        match x.rect_of_checked(other) {
            Err(detail) => {
                assert!(detail.contains("different X screen"), "{detail}");
            }
            other_result => panic!("expected Err for other-screen window, got {other_result:?}"),
        }

        let host = LinuxHost::new();
        *host.x11.lock().unwrap() = Some(Some(x));
        let _ = drain_warnings(&host);

        // Focus on the other screen: strict rect withheld,
        // warned once; the repeat dedups.
        conn.set_input_focus(InputFocus::PARENT, other, x11rb::CURRENT_TIME)
            .unwrap();
        sync();
        assert_eq!(host.foreground_window_rect_strict(), Some(None));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("different X screen"), "{warnings:?}");
        assert_eq!(host.foreground_window_rect_strict(), Some(None));
        assert!(drain_warnings(&host).is_empty());

        // Focus back on this screen: exact rect, re-armed.
        conn.set_input_focus(InputFocus::PARENT, same, x11rb::CURRENT_TIME)
            .unwrap();
        sync();
        assert_eq!(
            host.foreground_window_rect_strict(),
            Some(Some(Rect::new(10, 10, 110, 60)))
        );
        assert!(drain_warnings(&host).is_empty());
        conn.set_input_focus(InputFocus::PARENT, other, x11rb::CURRENT_TIME)
            .unwrap();
        sync();
        assert_eq!(host.foreground_window_rect_strict(), Some(None));
        assert_eq!(drain_warnings(&host).len(), 1);

        conn.set_input_focus(InputFocus::PARENT, roots[0], x11rb::CURRENT_TIME)
            .unwrap();
        conn.destroy_window(same).unwrap();
        conn.destroy_window(other).unwrap();
        sync();
    }

    /// Pointer on a different X screen than this connection's:
    /// `QueryPointer` against this screen's root replies
    /// `same_screen = false` with `root_x`/`root_y` still
    /// carrying the other screen's coordinates, so recording
    /// and `get_cursor_pos` must not report them as positions
    /// on this screen. Recording skips the event, the cursor
    /// query withholds the position with one warning (repeats
    /// dedup), and a same-screen read stays exact and re-arms.
    /// `xvfb-run -a -s "-screen 0 800x600x24 -screen 1
    /// 640x480x24" cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux::tests::linux_pointer_other_screen_under_xvfb`
    #[test]
    #[ignore = "needs a two-screen X11 DISPLAY (xvfb-run -s)"]
    fn linux_pointer_other_screen_under_xvfb() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        use x11rb::protocol::xtest::ConnectionExt as _;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, _screen_num) = x11rb::connect(None).unwrap();
        let roots: Vec<u32> = conn.setup().roots.iter().map(|s| s.root).collect();
        assert!(
            roots.len() >= 2,
            "needs two X screens, got {}: run under xvfb-run -a -s \
             \"-screen 0 800x600x24 -screen 1 640x480x24\"",
            roots.len()
        );
        let sync = || {
            conn.get_input_focus().unwrap().reply().unwrap();
        };
        let warp = |root: u32, x: i16, y: i16| {
            conn.warp_pointer(0u32, root, 0, 0, 0, 0, x, y).unwrap();
            sync();
        };
        let click = |root: u32, x: i16, y: i16| {
            // XTest ButtonPress/ButtonRelease, button 1.
            conn.xtest_fake_input(4, 1, 0, root, x, y, 0).unwrap();
            conn.xtest_fake_input(5, 1, 0, root, x, y, 0).unwrap();
            sync();
        };

        // Recording with the pointer on the other screen: no
        // move/button event may carry the other screen's
        // coordinates as if they were this screen's.
        warp(roots[0], 200, 150);
        let (tx, rx) = mpsc::channel::<LinuxRecordedEvent>();
        let mut recorder = LinuxInputRecorder::new();
        recorder.set_event_handler(move |ev, _event_ms| {
            let _ = tx.send(ev);
        });
        assert!(recorder.start(), "capture must start under Xvfb");
        warp(roots[1], 123, 45);
        click(roots[1], 123, 45);
        std::thread::sleep(Duration::from_millis(300));
        let bogus: Vec<LinuxRecordedEvent> = rx
            .try_iter()
            .filter(|ev| {
                matches!(
                    ev,
                    LinuxRecordedEvent::MouseMove { .. }
                        | LinuxRecordedEvent::MouseButton { .. }
                        | LinuxRecordedEvent::Scroll { .. }
                )
            })
            .collect();
        assert!(
            bogus.is_empty(),
            "other-screen pointer input recorded with bogus coords: {bogus:?}"
        );

        // Back on this screen, recording stays exact.
        warp(roots[0], 200, 150);
        click(roots[0], 200, 150);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen: Vec<LinuxRecordedEvent> = Vec::new();
        while Instant::now() < deadline
            && !seen.iter().any(|e| {
                matches!(
                    e,
                    LinuxRecordedEvent::MouseButton {
                        code: MouseEventCodes::LeftButtonDown,
                        x: 200,
                        y: 150
                    }
                )
            })
        {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                seen.push(ev);
            }
        }
        recorder.stop();
        assert!(
            seen.iter().any(|e| matches!(
                e,
                LinuxRecordedEvent::MouseButton {
                    code: MouseEventCodes::LeftButtonDown,
                    x: 200,
                    y: 150
                }
            )),
            "same-screen click not recorded exactly: {seen:?}"
        );

        // Cursor query: other screen withholds the position
        // and warns once; same screen is exact and re-arms.
        let host = LinuxHost::new();
        let _ = drain_warnings(&host);
        warp(roots[1], 123, 45);
        assert_eq!(host.get_cursor_pos(), None);
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("different X screen"), "{warnings:?}");
        assert_eq!(host.get_cursor_pos(), None);
        assert!(drain_warnings(&host).is_empty());
        warp(roots[0], 200, 150);
        assert_eq!(host.get_cursor_pos(), Some((200, 150)));
        assert!(drain_warnings(&host).is_empty());
        warp(roots[1], 123, 45);
        assert_eq!(host.get_cursor_pos(), None);
        assert_eq!(drain_warnings(&host).len(), 1);
        warp(roots[0], 200, 150);
    }

    #[test]
    fn window_op_refusal_warns_naming_caption_and_rearms_on_success() {
        // A found window the X server refuses (died between
        // enumeration and the op, connection lost) used to be
        // discarded silently on Linux, unlike Windows/macOS.
        // The warning names the caption, dedups while failures
        // repeat, re-arms after a success, and a not-found title
        // or a stop-racing refusal stays silent.
        let host = LinuxHost::new();
        let _ = drain_warnings(&host);
        host.report_window_op(
            "close window",
            "Untitled",
            Some(WindowOpOutcome::NotFound),
            &|| false,
        );
        assert!(drain_warnings(&host).is_empty());
        // Stop-racing refusal: silent, dedup slot preserved.
        host.report_window_op(
            "close window",
            "Untitled",
            Some(WindowOpOutcome::Failed("BadWindow".to_string())),
            &|| true,
        );
        assert!(drain_warnings(&host).is_empty());
        for _ in 0..2 {
            host.report_window_op(
                "close window",
                "Untitled",
                Some(WindowOpOutcome::Failed("BadWindow".to_string())),
                &|| false,
            );
        }
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("close window \"Untitled\" failed: BadWindow"),
            "warnings: {warnings:?}"
        );
        host.report_window_op(
            "close window",
            "Untitled",
            Some(WindowOpOutcome::Succeeded),
            &|| false,
        );
        host.report_window_op(
            "move window",
            "Untitled",
            Some(WindowOpOutcome::Failed("BadWindow".to_string())),
            &|| false,
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("move window \"Untitled\" failed"),
            "warnings: {warnings:?}"
        );
    }

    /// Checked window ops against a dead window id must report
    /// the server refusal instead of discarding it. Bare Xvfb
    /// has no WM, so the ops address the window directly.
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux::tests::window_ops_on_dead_window_report_refusal`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run, no WM)"]
    fn window_ops_on_dead_window_report_refusal() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let x = connect_x11().expect("connect to Xvfb");
        let dead = 0x00ff_ffff;
        assert!(x.close_window(dead).0.is_err());
        assert!(x.switch_to_window(dead).0.is_err());
        assert!(x.set_window_state(dead, 0).0.is_err());
        assert!(x.move_resize(dead, Rect::new(0, 0, 10, 10)).0.is_err());
    }

    #[test]
    fn window_titles_without_x11_queues_gui_warning_once() {
        // The window-picker combos (WAIT FOR WINDOW / IF WINDOW /
        // SWITCH / CLOSE / MOVE) populate from `window_titles`: on
        // Wayland-native/headless there is no X11 enumeration, so the
        // combo + Refresh silently stayed empty with no hint the
        // user must type the title by hand (or use XWayland/X11).
        // Queue the same once-per-kind GUI warning the playback
        // path already raises.
        if std::env::var_os("DISPLAY").is_some() {
            return; // real X11 desktop: enumeration works
        }
        let host = LinuxHost::new();
        assert!(host.window_titles().is_empty());
        assert!(host.window_titles().is_empty());
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("window list"),
            "warnings: {warnings:?}"
        );
        assert!(host.window_titles().is_empty());
        assert!(drain_warnings(&host).is_empty());
    }

    #[test]
    fn merge_modal_state_appends_once_and_keeps_existing() {
        assert_eq!(merge_modal_state(&[], 7), vec![7]);
        assert_eq!(merge_modal_state(&[3, 5], 7), vec![3, 5, 7]);
        assert_eq!(merge_modal_state(&[7, 3], 7), vec![7, 3]);
    }

    #[test]
    fn parse_net_workarea_takes_first_desktop_and_rejects_degenerate() {
        let bytes: Vec<u8> = [0u32, 24, 1920, 1056, 0, 0, 800, 600]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        assert_eq!(parse_net_workarea(&bytes), Some((0, 24, 1920, 1056)));
        assert_eq!(parse_net_workarea(&[]), None);
        assert_eq!(parse_net_workarea(&bytes[..12]), None);
        let zero: Vec<u8> = [0u32, 0, 0, 900]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        assert_eq!(parse_net_workarea(&zero), None);
    }

    #[test]
    fn linux_session_classification_matrix() {
        use LinuxSession::*;
        // (XDG_SESSION_TYPE, WAYLAND_DISPLAY, DISPLAY) -> session.
        let cases = [
            // Real desktops.
            ((Some("x11"), None, Some(":0")), X11),
            (
                (Some("wayland"), Some("wayland-1"), Some(":0")),
                WaylandXWayland,
            ),
            ((Some("wayland"), Some("wayland-1"), None), WaylandNative),
            // No session manager hints: WAYLAND_DISPLAY decides.
            ((None, None, Some(":0")), X11),
            ((None, Some("wayland-0"), Some(":1")), WaylandXWayland),
            ((None, Some("wayland-0"), None), WaylandNative),
            ((None, None, None), Headless),
            // tty/unspecified (cron, ssh, nested compositor).
            ((Some("tty"), None, None), Headless),
            ((Some("tty"), None, Some("localhost:10.0")), X11),
            ((Some("tty"), Some("wayland-0"), None), WaylandNative),
            // Explicit session type beats a leaked WAYLAND_DISPLAY,
            // and a Wayland session without WAYLAND_DISPLAY exported
            // (some compositors) is still Wayland.
            ((Some("x11"), Some("wayland-1"), Some(":0")), X11),
            ((Some("wayland"), None, Some(":0")), WaylandXWayland),
            ((Some("wayland"), None, None), WaylandNative),
            // Case/whitespace/empty values from broken launchers.
            ((Some(" Wayland "), Some(""), Some(" ")), WaylandNative),
            ((Some("X11"), None, Some("")), Headless),
            ((None, Some(""), Some(":0")), X11),
        ];
        for ((xdg, wayland, display), want) in cases {
            assert_eq!(
                classify_linux_session(xdg, wayland, display),
                want,
                "xdg={xdg:?} wayland={wayland:?} display={display:?}"
            );
        }
    }

    #[test]
    fn portal_decision_matrix() {
        use LinuxSession::*;
        // Default: portal exactly where X11 injection is a no-op.
        assert!(portal_decision(None, WaylandNative));
        assert!(!portal_decision(None, WaylandXWayland));
        assert!(!portal_decision(None, X11));
        assert!(!portal_decision(None, Headless));
        // Explicit override wins both ways (force in XWayland
        // sessions to reach native windows; opt out on native).
        assert!(portal_decision(Some("1"), WaylandXWayland));
        assert!(portal_decision(Some(" true "), X11));
        assert!(!portal_decision(Some("0"), WaylandNative));
        assert!(!portal_decision(Some("no"), WaylandNative));
        // Garbage falls back to the session default.
        assert!(portal_decision(Some("banana"), WaylandNative));
        assert!(!portal_decision(Some(""), X11));
    }

    #[test]
    fn portal_key_checked_without_keyboard_grant_reports_press_not_landed() {
        use KeyboardEventType::*;
        // A portal session can grant pointer without keyboard
        // (connect accepts either device alone) while the
        // clipboard still works, so TYPE TEXT writes its text,
        // fires the paste chord into a session with no keyboard,
        // and restores the snapshot — nothing pasted, no
        // warning, because the checked press reported vacuous
        // success. A press the backend knows cannot land must
        // report not-landed so the chord aborts with its
        // warning; a release stays vacuous (nothing could be
        // held through this route, so cleanup has no retry).
        assert!(!portal_key_event_can_land(false, KeyDown));
        assert!(!portal_key_event_can_land(false, KeyPress));
        assert!(portal_key_event_can_land(false, KeyUp));
        assert!(portal_key_event_can_land(true, KeyDown));
        assert!(portal_key_event_can_land(true, KeyPress));
        assert!(portal_key_event_can_land(true, KeyUp));
    }

    #[test]
    fn portal_mouse_checked_without_pointer_grant_reports_press_not_landed() {
        use MouseEventCodes::*;
        // Mirror of the keyboard case: a keyboard-only portal
        // session accepts the connect, so a mouse press, click
        // or wheel step the backend knows cannot land must
        // report not-landed instead of vacuous success — the
        // plain MOUSE path discards the checked result, so
        // vacuous success there is a silent no-op. A lone
        // release stays vacuous (nothing could be held through
        // this route, so cleanup has no retry), as do the
        // codes that inject nothing on any backend.
        for code in [
            LeftButtonDown,
            RightButtonDown,
            MiddleButtonDown,
            Click,
            RightClick,
            Wheel,
            HorizontalWheel,
        ] {
            assert!(!portal_mouse_event_can_land(false, code), "{code:?}");
            assert!(portal_mouse_event_can_land(true, code), "{code:?}");
        }
        for code in [
            LeftButtonUp,
            RightButtonUp,
            MiddleButtonUp,
            Move,
            Other(999),
        ] {
            assert!(portal_mouse_event_can_land(false, code), "{code:?}");
            assert!(portal_mouse_event_can_land(true, code), "{code:?}");
        }
    }

    #[test]
    fn portal_partial_grant_warning_names_the_missing_device() {
        // The plain Keyboard/MOUSE/move paths discard the
        // checked result, so a partial grant must surface as a
        // warn-once backend warning naming what will not land,
        // like the input-capture partial-grant warnings. A
        // full grant stays silent.
        assert_eq!(portal_partial_grant_warning(true, true), None);
        let (key, msg) = portal_partial_grant_warning(false, true).unwrap();
        assert_eq!(key, "portal-injection-pointer-only");
        assert!(msg.contains("pointer-only"), "{msg}");
        assert!(msg.contains("keyboard"), "{msg}");
        let (key, msg) = portal_partial_grant_warning(true, false).unwrap();
        assert_eq!(key, "portal-injection-keyboard-only");
        assert!(msg.contains("keyboard-only"), "{msg}");
        assert!(msg.contains("mouse"), "{msg}");
    }

    #[test]
    fn clipboard_counter_only_on_real_x11_clipboard() {
        use LinuxSession::*;
        // The counter watches the X11 selection, so it is
        // offered exactly when that selection is the clipboard
        // in a real X11 session: never for the portal
        // clipboard, and never under XWayland, where a native
        // copy and a persist takeover are both bridge-window
        // assertions.
        assert!(clipboard_counter_enabled(false, X11));
        assert!(!clipboard_counter_enabled(true, X11));
        assert!(!clipboard_counter_enabled(false, WaylandXWayland));
        assert!(!clipboard_counter_enabled(false, WaylandNative));
        assert!(!clipboard_counter_enabled(false, Headless));
        assert!(!clipboard_counter_enabled(true, WaylandNative));
    }

    #[test]
    fn linux_session_diagnostics_name_the_limitation() {
        // Full function stays silent; every degraded/partial mode
        // explains itself and points at the divergence record.
        assert_eq!(linux_session_diagnostic(LinuxSession::X11), None);
        let xwayland = linux_session_diagnostic(LinuxSession::WaylandXWayland).unwrap();
        assert!(xwayland.contains("XWayland clients only"), "{xwayland}");
        assert!(xwayland.contains("native Wayland"), "{xwayland}");
        let native = linux_session_diagnostic(LinuxSession::WaylandNative).unwrap();
        assert!(native.contains("without XWayland"), "{native}");
        assert!(native.contains("RemoteDesktop"), "{native}");
        assert!(native.contains("GlobalShortcuts"), "{native}");
        assert!(native.contains("InputCapture"), "{native}");
        assert!(native.contains("barrier-triggered"), "{native}");
        assert!(native.contains("Clipboard portal"), "{native}");
        assert!(native.contains("Enable XWayland"), "{native}");
        let headless = linux_session_diagnostic(LinuxSession::Headless).unwrap();
        assert!(headless.contains("headless"), "{headless}");
        // Wayland-native must not be conflated with headless.
        assert_ne!(native, headless);
        for msg in [xwayland, native, headless] {
            assert!(msg.contains("internal notes"), "{msg}");
        }
    }

    #[test]
    fn modal_dialog_degenerate_ids_are_refused() {
        assert!(!linux_x11_set_modal_dialog(0, 5));
        assert!(!linux_x11_set_modal_dialog(5, 0));
        assert!(!linux_x11_set_modal_dialog(5, 5));
    }

    /// Real X11 modal round-trip: transient-for + modal state land
    /// on the dialog window, a pre-existing state survives, and the
    /// `_NET_WM_STATE` add client message reaches a simulated WM
    /// (SubstructureRedirect on root). `xvfb-run -a cargo test -p
    /// openrecorder-engine --lib -- --ignored linux_x11_modal`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_modal_dialog_round_trip() {
        use x11rb::protocol::xproto::{
            ChangeWindowAttributesAux, CreateWindowAux, PropMode, WindowClass,
        };
        use x11rb::protocol::Event;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let atom = |name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let make_window = |x: i16| {
            let win = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                x,
                10,
                100,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap();
            conn.map_window(win).unwrap();
            win
        };
        // Simulate the WM so the client message is observable.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap();
        let owner = make_window(10);
        let dialog = make_window(200);
        // Pre-existing WM state must survive the merge.
        let above = atom("_NET_WM_STATE_ABOVE");
        conn.change_property(
            PropMode::REPLACE,
            dialog,
            atom("_NET_WM_STATE"),
            AtomEnum::ATOM,
            32,
            1,
            &above.to_ne_bytes(),
        )
        .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();

        assert!(linux_x11_set_modal_dialog(dialog, owner));

        let prop32 = |window: u32, property: u32| -> Vec<u32> {
            let reply = conn
                .get_property(false, window, property, AtomEnum::ANY, 0, 64)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(reply.format, 32);
            reply
                .value
                .chunks_exact(4)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect()
        };
        assert_eq!(
            prop32(dialog, u32::from(AtomEnum::WM_TRANSIENT_FOR)),
            vec![owner]
        );
        let states = prop32(dialog, atom("_NET_WM_STATE"));
        assert!(states.contains(&above), "existing state kept: {states:?}");
        assert!(
            states.contains(&atom("_NET_WM_STATE_MODAL")),
            "modal state set: {states:?}"
        );
        // The add-state client message reached the simulated WM.
        let mut saw_message = false;
        for _ in 0..200 {
            match conn.poll_for_event().unwrap() {
                Some(Event::ClientMessage(e))
                    if e.window == dialog && e.type_ == atom("_NET_WM_STATE") =>
                {
                    let data = e.data.as_data32();
                    assert_eq!(data[0], 1, "action=add");
                    assert_eq!(data[1], atom("_NET_WM_STATE_MODAL"));
                    saw_message = true;
                    break;
                }
                Some(_) => continue,
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        assert!(saw_message, "_NET_WM_STATE client message received");
        conn.destroy_window(dialog).unwrap();
        conn.destroy_window(owner).unwrap();
    }

    #[test]
    fn vk_mapping_letters_digits() {
        assert_eq!(vk_to_key(0x41), Some(Key::Unicode('a')));
        assert_eq!(vk_to_key(0x5A), Some(Key::Unicode('z')));
        assert_eq!(vk_to_key(0x30), Some(Key::Unicode('0')));
        assert_eq!(vk_to_key(0x39), Some(Key::Unicode('9')));
    }

    #[test]
    fn vk_mapping_named_and_modifiers() {
        assert_eq!(vk_to_key(0x0D), Some(Key::Return));
        assert_eq!(vk_to_key(0x1B), Some(Key::Escape));
        assert_eq!(vk_to_key(0xA2), Some(Key::LControl));
        assert_eq!(vk_to_key(0xA3), Some(Key::RControl));
        assert_eq!(vk_to_key(0xA4), Some(Key::Other(0xFFE9))); // Alt_L, not enigo LMenu=Menu
        assert_eq!(vk_to_key(0x5B), Some(Key::Meta));
        assert_eq!(vk_to_key(0x25), Some(Key::LeftArrow));
        assert_eq!(vk_to_key(0x70), Some(Key::F1));
        assert_eq!(vk_to_key(0x7B), Some(Key::F12));
        assert_eq!(vk_to_key(0x87), Some(Key::F24));
        assert_eq!(vk_to_key(0x60), Some(Key::Numpad0));
        assert_eq!(vk_to_key(0x69), Some(Key::Numpad9));
        assert_eq!(vk_to_key(0xBA), Some(Key::Unicode(';')));
        assert_eq!(vk_to_key(0xDE), Some(Key::Unicode('\'')));
    }

    #[test]
    fn vk_mapping_unmapped_is_none() {
        assert_eq!(vk_to_key(0x00), None);
        assert_eq!(vk_to_key(0x88), None); // F25: beyond enigo/Windows range here
        assert_eq!(vk_to_key(0xE5), None); // VK_PROCESSKEY is synthetic, no keysym
        assert_eq!(vk_to_keysym(0xE5), None);
        assert_eq!(vk_to_key(999), None);
        assert_eq!(vk_to_key(-1), None);
    }

    #[test]
    fn wheel_sub_notch_deltas_accumulate() {
        // 3 x 40 = one notch, remainder carries.
        let (c, r) = wheel_clicks(0, 40);
        assert_eq!((c, r), (0, 40));
        let (c, r) = wheel_clicks(r, 40);
        assert_eq!((c, r), (0, 80));
        let (c, r) = wheel_clicks(r, 40);
        assert_eq!((c, r), (1, 0));
        // Negative direction, and a multi-notch delta.
        assert_eq!(wheel_clicks(0, -120), (-1, 0));
        assert_eq!(wheel_clicks(30, 360), (3, 30));
        assert_eq!(wheel_clicks(-30, -360), (-3, -30));
        // Hand-edited huge deltas cap at the EditMouseForm range
        // instead of emitting millions of synthetic clicks, and the
        // residual add saturates instead of overflowing.
        assert_eq!(
            wheel_clicks(0, i32::MAX),
            (MAX_WHEEL_CLICKS, i32::MAX % 120)
        );
        assert_eq!(
            wheel_clicks(0, i32::MIN),
            (-MAX_WHEEL_CLICKS, i32::MIN % 120)
        );
        assert_eq!(wheel_clicks(119, i32::MAX).0, MAX_WHEEL_CLICKS);
    }

    #[test]
    fn pointer_position_withholds_other_screen_coords() {
        // Same screen: exact, including negative/edge values.
        assert_eq!(pointer_position(true, 123, 45), Some((123, 45)));
        assert_eq!(pointer_position(true, -1, 0), Some((-1, 0)));
        // Other screen: root_x/root_y are that screen's
        // coordinates — withheld, never reported as this
        // screen's position.
        assert_eq!(pointer_position(false, 123, 45), None);
        assert_eq!(pointer_position(false, 0, 0), None);
    }

    #[test]
    fn pointer_mapping_swap_detection() {
        // Identity and short maps are not swapped.
        assert!(!pointer_mapping_swapped(&[1, 2, 3, 4, 5]));
        assert!(!pointer_mapping_swapped(&[]));
        assert!(!pointer_mapping_swapped(&[3, 2]));
        // The left-handed 1<->3 swap, wheel buttons untouched.
        assert!(pointer_mapping_swapped(&[3, 2, 1, 4, 5, 6, 7]));
        // One-sided or middle-button remaps are not the swap.
        assert!(!pointer_mapping_swapped(&[3, 2, 3, 4, 5]));
        assert!(!pointer_mapping_swapped(&[1, 3, 2, 4, 5]));
        assert!(!pointer_mapping_swapped(&[2, 1, 3, 4, 5]));
    }

    /// Probe/regression: negative absolute coords (macro recorded on a
    /// Windows/macOS left-of-primary monitor, or a relative offset
    /// landing off-screen) must clamp to the edge, not silently leave
    /// the cursor where it was (enigo's X11 transport rejects
    /// negative/>i16 coords). Run:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_negative_cursor`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_negative_cursor_clamps_to_edge() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        host.set_cursor_pos(200, 150);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(host.get_cursor_pos(), Some((200, 150)));
        host.set_cursor_pos(-500, 150);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(host.get_cursor_pos(), Some((0, 150)));
        host.set_cursor_pos(200, -500);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(host.get_cursor_pos(), Some((200, 0)));
        // Beyond i16 enigo rejects the move outright — the cursor must
        // still land on the nearest edge, not stay put (a following
        // Click would hit whatever is under the old position).
        host.set_cursor_pos(200, 150);
        std::thread::sleep(std::time::Duration::from_millis(50));
        host.set_cursor_pos(-100_000, 150);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(host.get_cursor_pos(), Some((0, 150)));
        host.set_cursor_pos(200, 150);
        std::thread::sleep(std::time::Duration::from_millis(50));
        host.set_cursor_pos(100_000, 150);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let (x, y) = host.get_cursor_pos().expect("cursor pos");
        assert!(x > 1000 && y == 150, "expected right edge, got ({x},{y})");
    }

    /// WAIT FOR CURSOR on Linux: the X11 wait cursor (font-cursor
    /// glyph XC_watch, themed name "watch") must read as a wait
    /// cursor, and an ordinary arrow must not. Run:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_wait_cursor`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_wait_cursor_detected_by_name() {
        use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _};
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).expect("connect");
        {
            use x11rb::protocol::xfixes::ConnectionExt as _;
            conn.xfixes_query_version(5, 0)
                .expect("xfixes query")
                .reply()
                .expect("xfixes reply");
        }
        let root = conn.setup().roots[screen_num].root;
        let font = conn.generate_id().expect("font id");
        conn.open_font(font, b"cursor").expect("open cursor font");
        let set_glyph = |glyph: u16, name: &[u8]| {
            let cursor = conn.generate_id().expect("cursor id");
            conn.create_glyph_cursor(
                cursor,
                font,
                font,
                glyph,
                glyph + 1,
                0,
                0,
                0,
                0xffff,
                0xffff,
                0xffff,
            )
            .expect("create glyph cursor");
            // Raw-protocol glyph cursors are unnamed; libX11's
            // XCreateFontCursor and themed-cursor loaders set the
            // XFixes name, which is what real desktops present.
            {
                use x11rb::protocol::xfixes::ConnectionExt as _;
                conn.xfixes_set_cursor_name(cursor, name)
                    .expect("set cursor name");
            }
            conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().cursor(cursor))
                .expect("define root cursor");
            conn.flush().expect("flush");
        };
        let host = LinuxHost::new();
        // XC_watch = 150, XC_left_ptr = 68 (cursorfont glyphs).
        set_glyph(150, b"watch");
        assert!(host.is_wait_cursor(), "watch cursor must read as wait");
        set_glyph(68, b"left_ptr");
        assert!(!host.is_wait_cursor(), "arrow cursor must not read as wait");
    }

    #[test]
    fn wait_cursor_names_are_hourglass_only() {
        assert!(is_wait_cursor_name(b"watch"));
        assert!(is_wait_cursor_name(b"wait"));
        // "progress" is arrow+hourglass (IDC_APPSTARTING) — the
        // Windows check counts IDC_WAIT alone, so it must not wait.
        assert!(!is_wait_cursor_name(b"progress"));
        assert!(!is_wait_cursor_name(b"left_ptr"));
        assert!(!is_wait_cursor_name(b""));
        assert!(!is_wait_cursor_name(b"Watch"));
    }

    #[test]
    fn system_command_failure_is_reported_not_swallowed() {
        // Success passes.
        assert!(run_system_command(
            &["/bin/sh", "-c", "exit 0"],
            std::time::Duration::from_secs(5)
        )
        .is_ok());
        // Nonzero exit is an error carrying the tool's stderr.
        let err = run_system_command(
            &["/bin/sh", "-c", "echo 'no session' >&2; exit 3"],
            std::time::Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(err.contains("exit status: 3"), "{err}");
        assert!(err.contains("no session"), "{err}");
        // A hung tool is bounded, not waited on forever.
        let err = run_system_command(
            &["/bin/sh", "-c", "sleep 30"],
            std::time::Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(err.contains("did not finish"), "{err}");
        // A missing tool is an error, not silent success.
        assert!(run_system_command(
            &["openrecorder-no-such-tool-xyz"],
            std::time::Duration::from_secs(5)
        )
        .is_err());
    }

    #[test]
    fn system_command_wait_abandons_promptly_on_stop() {
        // SHUTDOWN/LOCK/VPN waits run 10-65 s; a stop mid-wait must
        // take effect promptly instead of at the tool's finish.
        let start = std::time::Instant::now();
        let outcome = run_system_command_stoppable(
            &["/bin/sh", "-c", "sleep 30"],
            std::time::Duration::from_secs(65),
            &|| start.elapsed() > std::time::Duration::from_millis(150),
        );
        assert_eq!(outcome, SystemCommandOutcome::Stopped);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "stop took {:?} to abandon the wait",
            start.elapsed()
        );
        // A stop already set at entry spawns nothing and returns
        // at once, even for a tool that would run long.
        let start = std::time::Instant::now();
        let outcome = run_system_command_stoppable(
            &["/bin/sh", "-c", "sleep 30"],
            std::time::Duration::from_secs(65),
            &|| true,
        );
        assert_eq!(outcome, SystemCommandOutcome::Stopped);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn system_command_drains_output_instead_of_deadlocking_on_full_pipe() {
        // Regression: stdout/stderr were piped but only read after
        // exit, so a tool writing more than the pipe buffer
        // (~64 KiB) blocked forever and was killed at the timeout —
        // a verbose `nmcli connection up` (RASCONNECT) would hang
        // the macro for the full 65 s and then report a bogus
        // timeout instead of its real result.
        let spew = "i=0; while [ $i -lt 4000 ]; do \
                    echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; \
                    echo 'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy' >&2; \
                    i=$((i+1)); done; echo 'real failure' >&2; exit 3";
        let err = run_system_command(&["/bin/sh", "-c", spew], std::time::Duration::from_secs(10))
            .unwrap_err();
        assert!(err.contains("exit status: 3"), "{err}");
        // Success with heavy output also completes.
        let spew_ok = "i=0; while [ $i -lt 4000 ]; do \
                       echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; \
                       i=$((i+1)); done; exit 0";
        assert!(run_system_command(
            &["/bin/sh", "-c", spew_ok],
            std::time::Duration::from_secs(10)
        )
        .is_ok());
    }

    #[test]
    fn system_command_failure_does_not_wait_for_grandchild_stderr() {
        // Regression: the first-stderr-line was collected by joining
        // the drain thread, which waits for pipe EOF. A grandchild
        // inheriting stderr (agent spawned by systemctl/nmcli)
        // keeps the pipe open after the tool exits, so a refused
        // shutdown/lock or failed VPN hung playback until the
        // grandchild exited — unbounded, past the command timeout.
        let start = std::time::Instant::now();
        let err = run_system_command(
            &[
                "/bin/sh",
                "-c",
                "sleep 30 >&2 & echo 'activation failed' >&2; exit 3",
            ],
            std::time::Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(err.contains("exit status: 3"), "{err}");
        assert!(err.contains("activation failed"), "{err}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "failure report waited on grandchild stderr: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn system_command_caps_retained_stderr_line() {
        // Regression: the stderr drain retained the whole first
        // line (`BufReader::lines`), so a misbehaving or wrapper
        // `systemctl`/`loginctl`/`nmcli` spewing one huge
        // newline-free line grew the retained buffer without
        // bound for the whole wait (up to 65 s) and then handed
        // the playback error / GUI warning a multi-megabyte
        // detail string. Retention is capped while draining
        // continues, so the verdict and the start of the real
        // failure line survive.
        let err = run_system_command(
            &[
                "/bin/sh",
                "-c",
                "head -c 1048576 /dev/zero | tr '\\0' 'x' >&2; \
                 echo ' tail' >&2; exit 3",
            ],
            std::time::Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(
            err.contains("exit status: 3"),
            "{}",
            &err[..err.len().min(200)]
        );
        assert!(err.contains("xxxx"), "{}", &err[..err.len().min(200)]);
        assert!(
            err.len() <= 8 * 1024 + 128,
            "retained error detail is {} bytes, over the cap",
            err.len()
        );
        // A huge whitespace-only first line is still skipped, not
        // mistaken for the failure detail once capped.
        let err = run_system_command(
            &[
                "/bin/sh",
                "-c",
                "head -c 65536 /dev/zero | tr '\\0' ' ' >&2; echo >&2; \
                 echo 'real failure' >&2; exit 3",
            ],
            std::time::Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(err.contains("real failure"), "{err}");
        // Non-UTF-8 stderr still yields a detail instead of
        // killing the drain (and with it, the pipe).
        let err = run_system_command(
            &[
                "/bin/sh",
                "-c",
                "printf '\\377\\376 bad bytes\\n' >&2; exit 3",
            ],
            std::time::Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(err.contains("bad bytes"), "{err}");
    }

    #[test]
    fn vpn_connect_failure_names_the_connection() {
        // The helper error alone ("failed to run nmcli: ...",
        // "nmcli exited with exit status: 4", a timeout) names no
        // connection when nmcli prints nothing, so a macro dialing
        // several connections cannot tell which one failed — the
        // Windows arm already names the entry. Keep the helper
        // detail after the name.
        let msg = vpn_connect_failure("Office VPN", "nmcli exited with exit status: 4");
        assert!(msg.contains("Office VPN"), "{msg}");
        assert!(msg.contains("nmcli exited with exit status: 4"), "{msg}");
    }

    #[test]
    fn nmcli_active_match_is_exact_and_unescapes_terse_names() {
        // Regression: RASCONNECT on an already-active VPN failed the
        // macro (`nmcli connection up` errors on duplicate
        // activation); the already-active check must recognise the
        // connection by exact name or UUID, including terse-mode
        // escaping of `:`/`\` in the name.
        let out = "Office VPN:11111111-2222-3333-4444-555555555555\n\
                   Corp\\:East:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n\
                   Wired connection 1:99999999-8888-7777-6666-555555555555\n";
        assert!(nmcli_active_connections_contain(out, "Office VPN"));
        assert!(nmcli_active_connections_contain(
            out,
            "11111111-2222-3333-4444-555555555555"
        ));
        assert!(nmcli_active_connections_contain(out, "Corp:East"));
        // Similar-but-not-equal names do not mask a real failure.
        assert!(!nmcli_active_connections_contain(out, "Office"));
        assert!(!nmcli_active_connections_contain(out, "office vpn"));
        assert!(!nmcli_active_connections_contain("", "Office VPN"));
        assert!(!nmcli_active_connections_contain(
            "no-separator",
            "Office VPN"
        ));
    }

    #[test]
    fn nmcli_probe_abandons_promptly_on_stop_and_kills_helper() {
        // Regression: the already-active probe after a failed
        // `nmcli connection up` blocked for its full 10 s timeout
        // without polling stop (stop was only checked before and
        // after it), so pressing stop during the probe left
        // playback hanging until the probe finished. A stop
        // mid-probe must return promptly with no verdict (`None`,
        // so the caller takes no further action), and the
        // read-only helper must be killed/reaped, not detached.
        let pid_file =
            std::env::temp_dir().join(format!("openrecorder-nmcli-probe-{}", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!("echo $$ > {}; exec sleep 30", pid_file.display());
        let start = std::time::Instant::now();
        let verdict = nmcli_already_active_stoppable(
            &["/bin/sh", "-c", &script],
            std::time::Duration::from_secs(10),
            "Office VPN",
            &|| start.elapsed() > std::time::Duration::from_millis(200),
        );
        assert_eq!(verdict, None, "stop mid-probe must yield no verdict");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "stop took {:?} to abandon the probe",
            start.elapsed()
        );
        // The helper was killed and reaped, not left running.
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("fake probe should have recorded its pid")
            .trim()
            .parse()
            .expect("pid file should hold a pid");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "probe helper {pid} still running after stop"
        );
        let _ = std::fs::remove_file(&pid_file);

        // A stop already set at entry spawns nothing.
        let marker = std::env::temp_dir().join(format!(
            "openrecorder-nmcli-probe-entry-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let script = format!("touch {}; exec sleep 30", marker.display());
        let start = std::time::Instant::now();
        let verdict = nmcli_already_active_stoppable(
            &["/bin/sh", "-c", &script],
            std::time::Duration::from_secs(10),
            "Office VPN",
            &|| true,
        );
        assert_eq!(verdict, None);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert!(!marker.exists(), "probe spawned despite stop at entry");
    }

    #[test]
    fn nmcli_probe_without_stop_keeps_verdict_and_failure_semantics() {
        // No stop: the probe's listing decides, exactly as
        // before the stop polling was added.
        let listing = "echo 'Office VPN:11111111-2222-3333-4444-555555555555'; \
                       echo 'Wired connection 1:99999999-8888-7777-6666-555555555555'";
        assert_eq!(
            nmcli_already_active_stoppable(
                &["/bin/sh", "-c", listing],
                std::time::Duration::from_secs(10),
                "Office VPN",
                &|| false,
            ),
            Some(true)
        );
        assert_eq!(
            nmcli_already_active_stoppable(
                &["/bin/sh", "-c", listing],
                std::time::Duration::from_secs(10),
                "Corp VPN",
                &|| false,
            ),
            Some(false)
        );
        // A failed or hung probe still reads as not-active (the
        // caller then reports the original activation error),
        // and the timeout still bounds a hung helper.
        assert_eq!(
            nmcli_already_active_stoppable(
                &["/bin/sh", "-c", "exit 3"],
                std::time::Duration::from_secs(10),
                "Office VPN",
                &|| false,
            ),
            Some(false)
        );
        let start = std::time::Instant::now();
        assert_eq!(
            nmcli_already_active_stoppable(
                &["/bin/sh", "-c", "exec sleep 30"],
                std::time::Duration::from_millis(150),
                "Office VPN",
                &|| false,
            ),
            Some(false)
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "hung probe not bounded by its timeout: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn nmcli_probe_caps_retained_output() {
        // Regression: the probe's drain thread retained every
        // byte the helper printed, so a misbehaving/wrapper
        // `nmcli` spewing stdout could grow the buffer without
        // bound inside the 10 s probe timeout (gigabytes) and
        // OOM the app mid-playback, after a failed activation.
        // Retention is capped at 256 KiB — far more than any
        // real active-connection list — while draining
        // continues so the helper never blocks on a full pipe,
        // and a truncated final line is dropped rather than
        // parsed as a bogus connection.
        let started = std::time::Instant::now();
        let outcome = run_system_command_capture_stoppable(
            &[
                "/bin/sh",
                "-c",
                "echo 'Office VPN:11111111-2222-3333-4444-555555555555'; \
                 head -c 1048576 /dev/zero | tr '\\0' 'x'",
            ],
            std::time::Duration::from_secs(10),
            &|| false,
        );
        let SystemCommandCaptureOutcome::Done(Ok(out)) = outcome else {
            panic!("probe capture should succeed, got {outcome:?}");
        };
        assert!(
            out.len() <= 256 * 1024,
            "retained {} bytes, over the cap",
            out.len()
        );
        assert_eq!(out, "Office VPN:11111111-2222-3333-4444-555555555555\n");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "spewing helper blocked or timed out: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn shutdown_codes_map_to_systemd_argv() {
        assert_eq!(shutdown_argv(1), Some(&["systemctl", "poweroff"][..]));
        assert_eq!(shutdown_argv(2), Some(&["systemctl", "reboot"][..]));
        assert_eq!(
            shutdown_argv(0),
            Some(&["loginctl", "terminate-session", "self"][..])
        );
        assert_eq!(shutdown_argv(3), None);
        assert_eq!(shutdown_argv(-1), None);
    }

    #[test]
    fn shutdown_and_lock_failures_queue_gui_warning_instead_of_panicking() {
        // A refused shutdown/lock (polkit, inhibitor, no systemd,
        // missing loginctl) used to panic into the playback error
        // surface on Linux, while the Windows/macOS arms queue a
        // warn-once backend warning and playback continues. The
        // fake runner keeps the test from touching the real
        // session; every failure logs, and each distinct action
        // queues for the GUI once (a refused restart must not
        // be suppressed by an earlier refused shutdown, while
        // the repeated lock refusal dialogs only once).
        let host = LinuxHost::new();
        let refuse = |_: &[&str], _: std::time::Duration, _: &dyn Fn() -> bool| {
            SystemCommandOutcome::Done(Err(
                "systemctl exited with exit status: 1: Access denied".to_string()
            ))
        };
        host.shutdown_system_with(1, &|| false, refuse);
        host.shutdown_system_with(2, &|| false, refuse);
        host.lock_workstation_with(&|| false, refuse);
        host.lock_workstation_with(&|| false, refuse);
        // Unknown codes stay a no-op and never invoke the runner.
        host.shutdown_system_with(3, &|| false, |_, _, _| panic!("runner must not run"));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("could not shut down") && warnings[0].contains("Access denied"),
            "warnings: {warnings:?}"
        );
        assert!(
            warnings[1].contains("could not restart"),
            "warnings: {warnings:?}"
        );
        assert!(
            warnings[2].contains("could not lock the workstation")
                && warnings[2].contains("NOT locked"),
            "warnings: {warnings:?}"
        );
        assert!(drain_warnings(&host).is_empty());
    }

    #[test]
    fn shutdown_and_lock_failures_after_stop_stay_silent() {
        // Stop landing while the helper wait is in flight, with
        // the helper then exiting nonzero (the wait returns the
        // failure verdict, not `Stopped`), must not queue the
        // failure warning for an abort the user asked for — the
        // macOS shutdown/lock arms and the Linux VPN arm already
        // re-check the flag before surfacing. The runner flips
        // the flag to simulate that landing.
        use std::sync::atomic::{AtomicBool, Ordering};
        let host = LinuxHost::new();
        let stopped = AtomicBool::new(false);
        let refuse_after_stop = |_: &[&str], _: std::time::Duration, _: &dyn Fn() -> bool| {
            stopped.store(true, Ordering::SeqCst);
            SystemCommandOutcome::Done(Err("denied".to_string()))
        };
        host.shutdown_system_with(1, &|| stopped.load(Ordering::SeqCst), refuse_after_stop);
        host.lock_workstation_with(&|| stopped.load(Ordering::SeqCst), refuse_after_stop);
        assert!(
            drain_warnings(&host).is_empty(),
            "no failure warning after stop"
        );
    }

    #[test]
    fn shutdown_and_lock_warnings_rearm_after_success() {
        // Refused -> succeeded -> refused again: the second
        // refusal warns again instead of staying latched.
        let host = LinuxHost::new();
        let refuse = |_: &[&str], _: std::time::Duration, _: &dyn Fn() -> bool| {
            SystemCommandOutcome::Done(Err("denied".to_string()))
        };
        let succeed = |_: &[&str], _: std::time::Duration, _: &dyn Fn() -> bool| {
            SystemCommandOutcome::Done(Ok(()))
        };
        host.lock_workstation_with(&|| false, refuse);
        host.lock_workstation_with(&|| false, refuse);
        assert_eq!(drain_warnings(&host).len(), 1);
        host.lock_workstation_with(&|| false, succeed);
        host.lock_workstation_with(&|| false, refuse);
        assert_eq!(drain_warnings(&host).len(), 1);
        host.shutdown_system_with(1, &|| false, refuse);
        assert_eq!(drain_warnings(&host).len(), 1);
        host.shutdown_system_with(1, &|| false, succeed);
        host.shutdown_system_with(1, &|| false, refuse);
        assert_eq!(drain_warnings(&host).len(), 1);
    }

    #[test]
    fn pending_warning_forget_rearms_kind_and_subject() {
        // A pending warning drained into the host gate, then
        // recovered, then recurring must claim afresh; a
        // not-yet-drained copy is dropped by the re-arm so the
        // recurrence stashes instead of deduping against it.
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        assert!(!warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        forget_pending_warning_key_into(&slot, "portal-hotkey-not-bound");
        assert!(slot.lock().unwrap().pending.is_empty());
        assert_eq!(
            slot.lock().unwrap().forgets.as_slice(),
            ["portal-hotkey-not-bound"]
        );
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));

        // Block-input latch: forget clears only its own kind.
        let warned: Mutex<Option<BlockWarningLatch>> = Mutex::new(None);
        let pending: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            BLOCK_INPUT_REGRAB_WARNING,
        ));
        assert!(!warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            BLOCK_INPUT_REGRAB_WARNING,
        ));
        forget_block_warning_into(&warned, "block-input-regrab");
        assert!(warn_block_once_into(
            &warned,
            &pending,
            "block-input-regrab",
            BLOCK_INPUT_REGRAB_WARNING,
        ));
    }

    #[test]
    fn pending_warning_recovery_before_drain_rearms_recurrence() {
        // Episode 1 claimed in the gate; episode 2 stashed
        // pending, then the degradation recovers and recurs
        // before any drain. The drain must apply the re-arm
        // before claiming episode 3 — claiming it against
        // episode 1's gate identity deduped and lost it when
        // the re-arms and the stash were taken under separate
        // locks and the recovery landed between the takes.
        let host = LinuxHost::new();
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        host.warn_backend("portal-hotkey-not-bound", "not bound".to_string());
        assert_eq!(drain_warnings(&host), vec!["not bound"]);
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        forget_pending_warning_key_into(&slot, "portal-hotkey-not-bound");
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        host.drain_pending_backend_warnings(&slot);
        assert_eq!(
            drain_warnings(&host),
            vec!["not bound (occurrence 2 in this session)"]
        );
        {
            let stash = slot.lock().unwrap();
            assert!(stash.pending.is_empty() && stash.forgets.is_empty());
        }
        // Recovery with no recurrence: the stale pending copy
        // must not surface at the drain, and a later recurrence
        // still claims afresh.
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        forget_pending_warning_key_into(&slot, "portal-hotkey-not-bound");
        host.drain_pending_backend_warnings(&slot);
        assert!(drain_warnings(&host).is_empty());
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        host.drain_pending_backend_warnings(&slot);
        assert_eq!(
            drain_warnings(&host),
            vec!["not bound (occurrence 3 in this session)"]
        );
    }

    #[test]
    fn pending_warning_rearm_applies_to_direct_recurrence_before_drain() {
        // The recovery is reported where no host is reachable,
        // so its re-arm sits in the pending stash; the
        // recurrence then reaches the host directly before any
        // drain. Judging it against the pre-recovery gate
        // identity deduped and lost it — the drain later
        // applied the re-arm, but the recurrence had already
        // passed. The direct claim must consume the pending
        // re-arm for its key, and a pending copy of the same
        // recurrence must not dialog a second time at the
        // drain.
        let host = LinuxHost::new();
        let slot: Mutex<PendingWarningStash> = Mutex::new(PendingWarningStash::default());
        host.warn_backend("portal-hotkey-not-bound", "not bound".to_string());
        assert_eq!(drain_warnings(&host), vec!["not bound"]);
        forget_pending_warning_key_into(&slot, "portal-hotkey-not-bound");
        assert!(warn_pending_once_into(
            &slot,
            "portal-hotkey-not-bound",
            "openrecorder: warning: not bound",
        ));
        assert_eq!(
            host.claim_warning_from(&slot, "portal-hotkey-not-bound", "not bound"),
            WarningClaim::Show { occurrence: 2 },
            "direct recurrence after a pending re-arm was deduped"
        );
        host.drain_pending_backend_warnings(&slot);
        assert!(
            drain_warnings(&host).is_empty(),
            "pending copy of the same recurrence dialoged again"
        );
        {
            let stash = slot.lock().unwrap();
            assert!(stash.pending.is_empty() && stash.forgets.is_empty());
        }
        // No intervening recovery: the repeat still dedups,
        // and an unrelated pending re-arm is not consumed by
        // a direct claim for another key.
        forget_pending_warning_key_into(&slot, "portal-hotkeys-session-closed");
        assert_eq!(
            host.claim_warning_from(&slot, "portal-hotkey-not-bound", "not bound"),
            WarningClaim::Duplicate
        );
        assert_eq!(
            slot.lock().unwrap().forgets.as_slice(),
            ["portal-hotkeys-session-closed"]
        );
    }

    #[test]
    fn shutdown_failure_warning_names_the_refused_action() {
        assert!(shutdown_failure_warning(0, "denied").contains("could not log off"));
        assert!(shutdown_failure_warning(2, "denied").contains("could not restart"));
        assert!(shutdown_failure_warning(1, "denied").contains("could not shut down"));
    }

    #[test]
    fn clipboard_write_failures_queue_gui_warning_once_per_operation() {
        // Creating the clipboard already queues a GUI warning, but
        // a set/clear failing on an established clipboard (X
        // connection lost mid-session) was swallowed with `let _`,
        // so SET/CLEAR CLIPBOARD silently left the old content in
        // place. Each distinct failure warns once per host (the
        // exact repeat stays deduplicated); a successful or
        // unavailable-backend result queues nothing here (the
        // unavailable case already warned at creation).
        let host = LinuxHost::new();
        host.report_clipboard_write("clipboard-set-failed", "set", Some(Err("gone")));
        host.report_clipboard_write("clipboard-set-failed", "set", Some(Err("gone")));
        host.report_clipboard_write("clipboard-set-failed", "set", Some(Err("gone again")));
        host.report_clipboard_write("clipboard-clear-failed", "clear", Some(Err("gone")));
        host.report_clipboard_write::<&str>("clipboard-set-failed", "set", Some(Ok(())));
        host.report_clipboard_write::<&str>("clipboard-clear-failed", "clear", None);
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        assert!(warnings[0].contains("clipboard set failed"), "{warnings:?}");
        assert!(warnings[1].contains("gone again"), "{warnings:?}");
        assert!(
            warnings[2].contains("clipboard clear failed"),
            "{warnings:?}"
        );
        // A landed write re-arms its operation's warning: the
        // same failure after the success warns again (as a
        // distinct occurrence line), while the clear warning,
        // with no successful clear between, stays latched.
        host.report_clipboard_write::<&str>("clipboard-set-failed", "set", Some(Ok(())));
        host.report_clipboard_write("clipboard-set-failed", "set", Some(Err("gone")));
        host.report_clipboard_write("clipboard-clear-failed", "clear", Some(Err("gone")));
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("clipboard set failed") && warnings[0].contains("occurrence 2"),
            "{warnings:?}"
        );
    }

    #[test]
    fn keep_awake_refcounts_and_tolerates_extra_release() {
        // Refcount only: whether an inhibitor is actually held
        // depends on the test machine's buses (headless CI holds
        // none, a desktop holds both) — either way the count must
        // pair up and an extra release must not underflow or
        // uninhibit another holder.
        let mut state = KeepAwakeState::default();
        state.release();
        assert_eq!(state.count, 0);
        state.acquire();
        state.acquire();
        assert_eq!(state.count, 2);
        state.release();
        assert_eq!(state.count, 1);
        state.release();
        assert_eq!(state.count, 0);
        assert!(state.session.is_none());
        assert!(state.logind_fd.is_none());
    }

    const MASKS_888: (u32, u32, u32) = (0x00ff_0000, 0x0000_ff00, 0x0000_00ff);

    #[test]
    fn zpixmap_32bpp_lsb_first_bgrx_to_rgb() {
        // Depth-24-in-32bpp, LSBFirst: bytes are B,G,R,X per pixel.
        let data = [0x30, 0x20, 0x10, 0xff, 0x03, 0x02, 0x01, 0x00];
        let rgb = zpixmap_to_rgb24(&data, 2, 1, 32, 32, true, MASKS_888).unwrap();
        assert_eq!(rgb, [0x10, 0x20, 0x30, 0x01, 0x02, 0x03]);
    }

    #[test]
    fn zpixmap_32bpp_msb_first_to_rgb() {
        // MSBFirst: bytes are X,R,G,B per pixel.
        let data = [0xff, 0x10, 0x20, 0x30];
        let rgb = zpixmap_to_rgb24(&data, 1, 1, 32, 32, false, MASKS_888).unwrap();
        assert_eq!(rgb, [0x10, 0x20, 0x30]);
    }

    #[test]
    fn zpixmap_24bpp_packed_rows_with_scanline_padding() {
        // 24bpp, pad 32: each 1px row is 3 bytes + 1 pad byte.
        let data = [0x30, 0x20, 0x10, 0xee, 0x03, 0x02, 0x01, 0xee];
        let rgb = zpixmap_to_rgb24(&data, 1, 2, 24, 32, true, MASKS_888).unwrap();
        assert_eq!(rgb, [0x10, 0x20, 0x30, 0x01, 0x02, 0x03]);
        // Unpadded last row is accepted too.
        let rgb = zpixmap_to_rgb24(&data[..7], 1, 2, 24, 32, true, MASKS_888).unwrap();
        assert_eq!(rgb, [0x10, 0x20, 0x30, 0x01, 0x02, 0x03]);
    }

    #[test]
    fn zpixmap_16bpp_565_scales_components() {
        let masks = (0xf800, 0x07e0, 0x001f);
        // Pure red, pure green, mid grey (16,32,16 -> 132,130,132).
        let px: [u16; 3] = [0xf800, 0x07e0, (16 << 11) | (32 << 5) | 16];
        let data: Vec<u8> = px.iter().flat_map(|p| p.to_le_bytes()).collect();
        let rgb = zpixmap_to_rgb24(&data, 3, 1, 16, 32, true, masks).unwrap();
        assert_eq!(rgb, [255, 0, 0, 0, 255, 0, 132, 130, 132]);
    }

    #[test]
    fn zpixmap_rejects_unsupported_or_short_payloads() {
        assert_eq!(
            zpixmap_to_rgb24(&[0; 8], 2, 1, 8, 32, true, MASKS_888),
            None
        );
        assert_eq!(
            zpixmap_to_rgb24(&[0; 4], 2, 1, 32, 32, true, MASKS_888),
            None
        );
        assert_eq!(zpixmap_to_rgb24(&[], 0, 1, 32, 32, true, MASKS_888), None);
        assert_eq!(
            zpixmap_to_rgb24(&[0; 4], 1, 1, 32, 32, true, (0, 0xff00, 0xff)),
            None
        );
        // Non-contiguous mask is not a TrueColor visual.
        assert_eq!(
            zpixmap_to_rgb24(&[0; 4], 1, 1, 32, 32, true, (0xff00ff, 0xff00, 0xff)),
            None
        );
    }

    #[test]
    fn clamp_to_root_intersects_and_rejects_offscreen() {
        assert_eq!(
            clamp_to_root(Rect::new(-10, -5, 100, 50), 1280, 800),
            Some(Rect::new(0, 0, 100, 50))
        );
        assert_eq!(
            clamp_to_root(Rect::new(1200, 700, 2000, 900), 1280, 800),
            Some(Rect::new(1200, 700, 1280, 800))
        );
        assert_eq!(clamp_to_root(Rect::new(-50, 0, -1, 10), 1280, 800), None);
        assert_eq!(clamp_to_root(Rect::new(0, 800, 10, 900), 1280, 800), None);
        assert_eq!(clamp_to_root(Rect::new(10, 10, 10, 20), 1280, 800), None);
    }

    #[test]
    fn primary_size_prefers_primary_crtc_then_active_then_root() {
        // Dual 1920 monitors: root union 3840 wide, primary 1920.
        assert_eq!(
            primary_size_from(Some((1920, 1080)), &[(1920, 1080)], (3840, 1080)),
            (1920, 1080)
        );
        assert_eq!(
            primary_size_from(None, &[(2560, 1440), (1920, 1080)], (4480, 1440)),
            (2560, 1440)
        );
        assert_eq!(primary_size_from(None, &[], (1280, 800)), (1280, 800));
        assert_eq!(
            primary_size_from(Some((0, 0)), &[(0, 1080)], (1280, 800)),
            (1280, 800)
        );
    }

    #[test]
    fn primary_origin_prefers_primary_crtc_then_active_then_root() {
        // Secondary left of the primary: root union starts at the
        // secondary, the primary CRTC sits at x=1920. Pinning a
        // fullscreen overlay to (0,0) would cover the secondary.
        assert_eq!(
            primary_origin_from(
                Some((1920, 0, 1920, 1080)),
                &[(0, 0, 1920, 1080), (1920, 0, 1920, 1080)]
            ),
            (1920, 0)
        );
        // No RandR primary: first active CRTC (mirrors size choice).
        assert_eq!(
            primary_origin_from(None, &[(0, 1080, 1920, 1080), (0, 0, 1920, 1080)]),
            (0, 1080)
        );
        assert_eq!(primary_origin_from(None, &[]), (0, 0));
        // Degenerate primary rect falls through like the size path.
        assert_eq!(
            primary_origin_from(Some((1920, 0, 0, 1080)), &[(0, 0, 1920, 1080)]),
            (0, 0)
        );
    }

    #[test]
    fn portal_union_bounds_covers_offset_and_negative_monitors() {
        let stream = |x, y, w, h, geo| PortalStream {
            node_id: 0,
            pipewire_serial: None,
            x,
            y,
            width: w,
            height: h,
            has_geometry: geo,
        };
        // Granted monitor right of the primary: bounds must start
        // at its real origin, not (0,0).
        assert_eq!(
            portal_union_bounds(&[stream(1920, 0, 1920, 1080, true)]),
            Some(Rect::new(1920, 0, 3840, 1080))
        );
        // Two granted monitors, one left/above (negative origin).
        assert_eq!(
            portal_union_bounds(&[
                stream(-1920, -200, 1920, 1080, true),
                stream(0, 0, 1920, 1080, true),
                stream(5000, 5000, 800, 600, false),
            ]),
            Some(Rect::new(-1920, -200, 1920, 1080))
        );
        assert_eq!(portal_union_bounds(&[]), None);
        assert_eq!(portal_union_bounds(&[stream(0, 0, 0, 1080, true)]), None);
    }

    #[test]
    fn decode_title_utf8_latin1_nul_and_truncation() {
        assert_eq!(
            decode_title("caf\u{e9} \u{2615}".as_bytes(), true).as_deref(),
            Some("caf\u{e9} \u{2615}")
        );
        // WM_NAME STRING is Latin-1: 0xe9 is é, not invalid UTF-8.
        assert_eq!(
            decode_title(b"caf\xe9", false).as_deref(),
            Some("caf\u{e9}")
        );
        assert_eq!(decode_title(b"Title\0\0", true).as_deref(), Some("Title"));
        assert_eq!(decode_title(b"", true), None);
        assert_eq!(decode_title(b"\0\0", false), None);
        // Past the old 255-char cut the title now survives whole,
        // up to the bound every backend shares.
        let long = vec![b'a'; 300];
        assert_eq!(decode_title(&long, true).unwrap().chars().count(), 300);
        let huge = vec![b'a'; super::super::window_title::MAX_WINDOW_TITLE_CHARS + 100];
        assert_eq!(
            decode_title(&huge, true).unwrap().chars().count(),
            super::super::window_title::MAX_WINDOW_TITLE_CHARS
        );
        // Multi-byte titles count characters, not bytes: 400 CJK
        // chars (1200 UTF-8 bytes) stay intact.
        let cjk = "\u{6f22}".repeat(400);
        assert_eq!(decode_title(cjk.as_bytes(), true).as_deref(), Some(&*cjk));
    }

    #[test]
    fn linux_window_dead_error_codes() {
        // BadWindow (property/tree/attribute/translate) and
        // BadDrawable (GetGeometry) both mean the matched
        // window is gone; every other code is a real failure
        // that must keep its failure signal.
        assert!(x11_error_is_dead_window(3));
        assert!(x11_error_is_dead_window(9));
        for code in [0, 1, 2, 4, 5, 6, 7, 8, 10, 11, 255] {
            assert!(!x11_error_is_dead_window(code), "code {code}");
        }
    }

    #[test]
    fn parse_u32s_format32_only() {
        let mut bytes = Vec::new();
        for v in [1u32, 0xdead_beef, 42] {
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
        bytes.push(0xff); // trailing partial CARD32 is dropped
        assert_eq!(parse_u32s(&bytes, 32), [1, 0xdead_beef, 42]);
        assert!(parse_u32s(&bytes, 8).is_empty());
        assert!(parse_u32s(&[], 32).is_empty());
    }

    #[test]
    fn wm_window_candidates_prefer_stacking_order() {
        // Stacking (bottom-to-top) wins over mapping order, so the
        // last-match title lookup lands on the topmost window;
        // client-list-only windows sink to the bottom instead of
        // vanishing or shadowing stacked ones.
        assert_eq!(
            wm_window_candidates(Some(vec![3, 2, 1]), Some(vec![1, 2, 3, 4])),
            Some(vec![4, 3, 2, 1])
        );
        // No stacking list: mapping order is all there is.
        assert_eq!(
            wm_window_candidates(None, Some(vec![1, 2])),
            Some(vec![1, 2])
        );
        assert_eq!(
            wm_window_candidates(Some(vec![]), Some(vec![1, 2])),
            Some(vec![1, 2])
        );
        // Neither property: caller falls back to root children.
        assert_eq!(wm_window_candidates(None, None), None);
        // Present but empty: the WM asserts no managed windows.
        assert_eq!(wm_window_candidates(Some(vec![]), None), Some(vec![]));
        assert_eq!(
            wm_window_candidates(Some(vec![]), Some(vec![])),
            Some(vec![])
        );
    }

    /// A window match collected before X11 enumeration failed
    /// partway still counts, but acting on it must not be
    /// silent: a later matching window may have been missed.
    /// No match plus a failure is the lookup throw naming the
    /// caption, never a silent not-found; a clean enumeration
    /// re-arms the warn-once on both surfaces, and a stop racing
    /// the enumeration suppresses both the warning and the
    /// throw for the aborted command.
    #[test]
    fn linux_window_partial_enumeration_warns_once_and_rearms_after_clean_scan() {
        let failure = || Some("reading _NET_CLIENT_LIST failed: BadAtom".to_string());
        let gate = std::cell::RefCell::new(WarningGate::default());
        let claims = std::cell::RefCell::new(Vec::new());
        let messages = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            claims.borrow_mut().push(gate.borrow_mut().claim(key, &msg));
            messages.borrow_mut().push((key.to_string(), msg));
        };
        let rearm = |key: &str| gate.borrow_mut().forget_key(key);

        // Match + failure: counts, warns once naming the caption.
        assert!(linux_window_exists_from_enumeration(
            true,
            failure(),
            "Alpha",
            Some(&sink),
            Some(&rearm),
            &|| false,
        ));
        // Same episode (WAIT polls): duplicate, no re-warn.
        assert!(linux_window_exists_from_enumeration(
            true,
            failure(),
            "Alpha",
            Some(&sink),
            Some(&rearm),
            &|| false,
        ));
        assert_eq!(
            *claims.borrow(),
            vec![
                WarningClaim::Show { occurrence: 1 },
                WarningClaim::Duplicate,
            ]
        );
        let (key, msg) = messages.borrow()[0].clone();
        assert_eq!(key, "linux-window-partial-enumeration");
        assert!(msg.contains("\"Alpha\""), "{msg}");
        assert!(msg.contains("_NET_CLIENT_LIST"), "{msg}");
        assert!(msg.contains("may have been missed"), "{msg}");

        // Clean scan ends the episode; the next partial failure
        // warns again as a new occurrence.
        assert!(linux_window_exists_from_enumeration(
            true,
            None,
            "Alpha",
            Some(&sink),
            Some(&rearm),
            &|| false,
        ));
        assert!(linux_window_exists_from_enumeration(
            true,
            failure(),
            "Alpha",
            Some(&sink),
            Some(&rearm),
            &|| false,
        ));
        assert_eq!(
            claims.borrow().last(),
            Some(&WarningClaim::Show { occurrence: 2 })
        );

        // No match + failure: throw naming the caption, not a
        // trusted not-found. Clean no-match stays plain false.
        let msg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            linux_window_exists_from_enumeration(
                false,
                failure(),
                "Beta",
                Some(&sink),
                Some(&rearm),
                &|| false,
            )
        }))
        .unwrap_err()
        .downcast::<String>()
        .map(|s| *s)
        .unwrap_or_default();
        assert!(msg.contains("\"Beta\""), "{msg}");
        assert!(msg.contains("not a \"window not found\""), "{msg}");
        assert!(!linux_window_exists_from_enumeration(
            false,
            None,
            "Beta",
            Some(&sink),
            Some(&rearm),
            &|| false,
        ));

        // Stop racing the enumeration: no throw, no warning for
        // the aborted command.
        let before = messages.borrow().len();
        assert!(!linux_window_exists_from_enumeration(
            false,
            failure(),
            "Beta",
            Some(&sink),
            Some(&rearm),
            &|| true,
        ));
        assert!(linux_window_exists_from_enumeration(
            true,
            failure(),
            "Gamma",
            Some(&sink),
            Some(&rearm),
            &|| true,
        ));
        assert_eq!(messages.borrow().len(), before);
    }

    /// CLOSE/SWITCH/MOVE outcome split: a match collected
    /// before a partway enumeration failure still runs the op
    /// and surfaces as a partial-enumeration warning (a refusal
    /// on that match carries both facts); no match plus a
    /// failure is enumeration-failed, distinct from the silent
    /// clean not-found.
    #[test]
    fn linux_window_op_outcome_splits_partial_and_failed_enumeration() {
        let failure = || Some("querying the root window tree failed: IoError".to_string());
        assert_eq!(
            linux_window_op_outcome("close window", "Alpha", false, None, None),
            WindowOpOutcome::NotFound
        );
        match linux_window_op_outcome("close window", "Alpha", false, failure(), None) {
            WindowOpOutcome::EnumerationFailed(msg) => {
                assert!(
                    msg.contains("close window \"Alpha\" could not run"),
                    "{msg}"
                );
                assert!(msg.contains("not a \"window not found\""), "{msg}");
            }
            other => panic!("expected EnumerationFailed, got {other:?}"),
        }
        assert_eq!(
            linux_window_op_outcome("close window", "Alpha", true, None, Some((Ok(()), None))),
            WindowOpOutcome::Succeeded
        );
        match linux_window_op_outcome(
            "close window",
            "Alpha",
            true,
            failure(),
            Some((Ok(()), None)),
        ) {
            WindowOpOutcome::Degraded(msg) => {
                assert!(msg.contains("ran on a matching window"), "{msg}");
                assert!(msg.contains("may not be the intended one"), "{msg}");
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
        match linux_window_op_outcome(
            "close window",
            "Alpha",
            true,
            failure(),
            Some((Err("BadWindow".to_string()), None)),
        ) {
            WindowOpOutcome::Failed(detail) => {
                assert!(detail.starts_with("BadWindow"), "{detail}");
                assert!(detail.contains("ran on a matching window"), "{detail}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // WM detection failing routes the leg through the
        // direct X11 fallback: success is degraded (a running
        // WM may override it), a refusal carries both facts,
        // and both degradations together carry both notes.
        let routing = || Some("reading _NET_SUPPORTING_WM_CHECK failed: BadAtom".to_string());
        match linux_window_op_outcome(
            "close window",
            "Alpha",
            true,
            None,
            Some((Ok(()), routing())),
        ) {
            WindowOpOutcome::Degraded(msg) => {
                assert!(
                    msg.contains("whether a window manager is running could not be determined"),
                    "{msg}"
                );
                assert!(msg.contains("may override or ignore"), "{msg}");
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
        match linux_window_op_outcome(
            "close window",
            "Alpha",
            true,
            failure(),
            Some((Err("BadWindow".to_string()), routing())),
        ) {
            WindowOpOutcome::Failed(detail) => {
                assert!(detail.starts_with("BadWindow"), "{detail}");
                assert!(detail.contains("ran on a matching window"), "{detail}");
                assert!(
                    detail.contains("whether a window manager is running"),
                    "{detail}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // MOVE's two passes: an enumeration failure on either
        // leg surfaces instead of a silent success/not-found,
        // and a state leg that acted on a pre-failure match
        // whose window then vanishes for the rect leg is the
        // disappeared refusal carrying the partial note.
        let partial = || {
            linux_window_op_outcome(
                "move window",
                "Alpha",
                true,
                failure(),
                Some((Ok(()), None)),
            )
        };
        let enum_failed =
            || linux_window_op_outcome("move window", "Alpha", false, failure(), None);
        assert!(matches!(
            combine_move_window_outcomes(partial(), WindowOpOutcome::Succeeded),
            WindowOpOutcome::Degraded(_)
        ));
        assert!(matches!(
            combine_move_window_outcomes(WindowOpOutcome::Succeeded, enum_failed()),
            WindowOpOutcome::EnumerationFailed(_)
        ));
        assert!(matches!(
            combine_move_window_outcomes(enum_failed(), WindowOpOutcome::Succeeded),
            WindowOpOutcome::EnumerationFailed(_)
        ));
        match combine_move_window_outcomes(partial(), WindowOpOutcome::NotFound) {
            WindowOpOutcome::Failed(detail) => {
                assert!(detail.contains("disappeared"), "{detail}");
                assert!(detail.contains("ran on a matching window"), "{detail}");
            }
            other => panic!("expected disappeared Failed, got {other:?}"),
        }
        assert_eq!(
            combine_move_window_outcomes(WindowOpOutcome::Succeeded, WindowOpOutcome::NotFound),
            WindowOpOutcome::Failed("the window disappeared before it could be moved".to_string())
        );
        assert_eq!(
            combine_move_window_outcomes(WindowOpOutcome::NotFound, WindowOpOutcome::NotFound),
            WindowOpOutcome::NotFound
        );
    }

    /// Enumeration-failed and partial window-op outcomes warn
    /// once under their own key (stop-gated), and a clean
    /// outcome — success or genuine not-found — re-arms it.
    #[test]
    fn linux_window_op_enumeration_failure_warns_once_and_rearms_on_clean() {
        let host = LinuxHost::new();
        let _ = drain_warnings(&host);
        let failed = || {
            Some(WindowOpOutcome::EnumerationFailed(
                "close window \"Alpha\" could not run: enumeration failed".to_string(),
            ))
        };
        // Stop-racing failure: silent, dedup slot preserved.
        host.report_window_op("close window", "Alpha", failed(), &|| true);
        assert!(drain_warnings(&host).is_empty());
        host.report_window_op("close window", "Alpha", failed(), &|| false);
        host.report_window_op("close window", "Alpha", failed(), &|| false);
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("could not run"), "{warnings:?}");
        // A clean not-found re-arms: the next failure warns again.
        host.report_window_op(
            "close window",
            "Alpha",
            Some(WindowOpOutcome::NotFound),
            &|| false,
        );
        host.report_window_op(
            "close window",
            "Alpha",
            Some(WindowOpOutcome::Degraded(
                "close window \"Alpha\" ran on a matching window already found".to_string(),
            )),
            &|| false,
        );
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("ran on a matching window"),
            "{warnings:?}"
        );
    }

    /// Picker, lookup, ops and MOVE-probe enumerate the same
    /// desktop windows under different warn-once keys: a clean
    /// enumeration on one surface ends the failure episode for
    /// the whole family, or the next failure on another surface
    /// stays silent (a clean picker scan after a playback
    /// failure, and vice versa). The refusal key and the
    /// foreground-determination keys are not enumeration keys:
    /// a clean list proves nothing about a refused op or a
    /// still-failing foreground read.
    #[test]
    fn linux_clean_enumeration_rearms_window_warning_family() {
        let host = LinuxHost::new();
        let _ = drain_warnings(&host);
        let family = [
            "window-list-unavailable",
            "linux-window-partial-enumeration",
            "linux-window-enumeration-unavailable",
            "linux-window-info-unavailable",
            "window-lookup-unavailable",
            "window-ops-unavailable",
        ];
        for key in family {
            host.warn_backend(key, format!("{key} failed"));
        }
        host.warn_backend("linux-window-ops", "refused".to_string());
        host.warn_backend(
            "linux-window-lookup-partial-enumeration",
            "foreground failed".to_string(),
        );
        assert_eq!(drain_warnings(&host).len(), family.len() + 2);
        // Same episode: repeats stay latched.
        for key in family {
            host.warn_backend(key, format!("{key} failed"));
        }
        assert!(drain_warnings(&host).is_empty());
        // A clean enumeration (genuine not-found after a clean
        // scan) re-arms the whole family.
        host.report_window_op(
            "close window",
            "Alpha",
            Some(WindowOpOutcome::NotFound),
            &|| false,
        );
        for key in family {
            host.warn_backend(key, format!("{key} failed"));
        }
        assert_eq!(drain_warnings(&host).len(), family.len());
        // The family is exactly those keys: no refusal, no
        // foreground-determination key.
        assert_eq!(LINUX_WINDOW_ENUMERATION_WARNING_KEYS, family);
        assert!(!LINUX_WINDOW_ENUMERATION_WARNING_KEYS.contains(&"linux-window-ops"));
        assert!(!LINUX_WINDOW_ENUMERATION_WARNING_KEYS
            .contains(&"linux-window-lookup-partial-enumeration"));
        // A clean enumeration re-arm (the picker/lookup/probe
        // legs call the same helper) leaves the refusal and
        // foreground warnings latched: repeats stay silent.
        // (The clean op above also re-armed the refusal key,
        // so latch both again first.)
        host.warn_backend("linux-window-ops", "refused".to_string());
        host.warn_backend(
            "linux-window-lookup-partial-enumeration",
            "foreground failed".to_string(),
        );
        let _ = drain_warnings(&host);
        host.rearm_window_enumeration_warnings();
        host.warn_backend("linux-window-ops", "refused".to_string());
        host.warn_backend(
            "linux-window-lookup-partial-enumeration",
            "foreground failed".to_string(),
        );
        assert!(drain_warnings(&host).is_empty());
    }

    /// Process picker and playback enumerate the same `/proc`
    /// list under different keys: a clean scan on either
    /// surface re-arms both.
    #[test]
    fn linux_clean_scan_rearms_process_warning_family() {
        let host = LinuxHost::new();
        let _ = drain_warnings(&host);
        assert_eq!(
            LINUX_PROCESS_ENUMERATION_WARNING_KEYS,
            [
                "linux-process-list-unavailable",
                "linux-process-partial-enumeration",
            ]
        );
        for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
            host.warn_backend(key, format!("{key} failed"));
        }
        assert_eq!(drain_warnings(&host).len(), 2);
        for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
            host.warn_backend(key, format!("{key} failed"));
        }
        assert!(drain_warnings(&host).is_empty());
        host.rearm_process_enumeration_warnings();
        for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
            host.warn_backend(key, format!("{key} failed"));
        }
        assert_eq!(drain_warnings(&host).len(), 2);
    }

    #[test]
    fn window_state_code_minimized_beats_maximized() {
        assert_eq!(window_state_code(true, true, true, false), 1);
        assert_eq!(window_state_code(false, false, false, true), 1);
        assert_eq!(window_state_code(false, true, true, false), 2);
        // One axis only is a snap, not maximized.
        assert_eq!(window_state_code(false, true, false, false), 0);
        assert_eq!(window_state_code(false, false, false, false), 0);
    }

    #[test]
    fn moveresize_and_state_message_payloads() {
        let data = moveresize_data(Rect::new(10, 20, 110, 70));
        assert_eq!(data[1..], [10, 20, 100, 50]);
        assert_eq!(data[0] & 0xff, 1, "NorthWest gravity");
        assert_eq!(data[0] >> 8 & 0xf, 0xf, "x/y/w/h present");
        assert_eq!(data[0] >> 12 & 0xf, 1, "source = application");
        // Degenerate sizes clamp to 1 (X rejects 0 geometry).
        assert_eq!(moveresize_data(Rect::new(0, 0, 0, -5))[3..], [1, 1]);
        // Oversized geometry clamps to the X11 wire range instead
        // of truncating (width 2_000_000_000 used to land as 37888,
        // x=70000 as 4464).
        assert_eq!(
            moveresize_data(Rect::new(0, 0, 2_000_000_000, 70_000))[3..],
            [65_535, 65_535]
        );
        // x/y clamp to the INT16 wire range too (the dialog's
        // ±100000 already exceeds it; the EWMH payload used to
        // carry them raw for the WM to truncate).
        assert_eq!(
            moveresize_data(Rect::new(100_000, -100_000, 100_100, -99_900))[1..3],
            [32_767, (-32_768i32) as u32]
        );
        assert_eq!(
            moveresize_data(Rect::new(i32::MAX, i32::MIN, i32::MAX, i32::MIN))[1..],
            [32_767, (-32_768i32) as u32, 1, 1]
        );
        assert_eq!(clamp_x11_coord(70_000), 32_767);
        assert_eq!(clamp_x11_coord(-70_000), -32_768);
        assert_eq!(clamp_x11_coord(-50), -50);
        assert_eq!(clamp_x11_size(0), 1);
        assert_eq!(clamp_x11_size(-5), 1);
        assert_eq!(net_wm_state_data(1, 7, 8), [1, 7, 8, 1, 0]);
        assert_eq!(net_wm_state_data(0, 7, 0), [0, 7, 0, 1, 0]);
    }

    #[test]
    fn frame_extents_expand_client_rect() {
        assert_eq!(
            apply_frame_extents(Rect::new(100, 100, 300, 200), [5, 5, 30, 5]),
            Rect::new(95, 70, 305, 205)
        );
        assert_eq!(
            apply_frame_extents(Rect::new(0, 0, 10, 10), [0, 0, 0, 0]),
            Rect::new(0, 0, 10, 10)
        );
        // Hostile property values saturate instead of wrapping
        // negative / overflowing the edge arithmetic.
        assert_eq!(
            apply_frame_extents(Rect::new(0, 0, 10, 10), [u32::MAX; 4]),
            Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX)
        );
    }

    #[test]
    fn translated_origin_rejects_other_screen() {
        assert_eq!(translated_window_origin(true, 30, 40), Ok((30, 40)));
        assert_eq!(translated_window_origin(true, -5, 0), Ok((-5, 0)));
        // Other screen: dst coords are meaningless here (0, 0
        // in practice) and must not become a rect at the
        // root's top-left corner.
        let err = translated_window_origin(false, 0, 0).unwrap_err();
        assert!(err.contains("different X screen"), "{err}");
        assert!(translated_window_origin(false, 30, 40).is_err());
    }

    #[test]
    fn keysym_vk_round_trip() {
        for vk in [
            0x41, 0x5A, 0x30, 0x39, 0x0D, 0x1B, 0x20, 0x25, 0x70, 0x7B, 0x87, 0x60, 0x69, 0xBA,
            0xDE, 0xA0, 0xA5, 0x5B, 0x5C,
        ] {
            let ks = vk_to_keysym(vk).unwrap_or_else(|| panic!("vk {vk:#x} has no keysym"));
            assert_eq!(keysym_to_vk(ks), Some(vk), "vk {vk:#x} via keysym {ks:#x}");
        }
        assert_eq!(keysym_to_vk(0x61), Some(0x41)); // a
        assert_eq!(keysym_to_vk(0xFFEA), Some(0xA5)); // Alt_R
                                                      // Keypad navigation keysyms are the FIRST keysym of every
                                                      // numpad digit key in the standard X11 keymap
                                                      // ([KP_Home, KP_7, ...]), so they must resolve to the numpad
                                                      // VK or numpad digits never record at all.
        assert_eq!(keysym_to_vk(0xFF95), Some(0x67)); // KP_Home -> NUMPAD7
        assert_eq!(keysym_to_vk(0xFF9D), Some(0x65)); // KP_Begin -> NUMPAD5
        assert_eq!(keysym_to_vk(0xFF9E), Some(0x60)); // KP_Insert -> NUMPAD0
        assert_eq!(keysym_to_vk(0xFF9F), Some(0x6E)); // KP_Delete -> DECIMAL
                                                      // Chunk resolution: first mappable keysym wins, unmapped
                                                      // leading levels are skipped.
        assert_eq!(
            vk_for_keysym_chunk(&[0xFF95, 0xFFB7, 0xFF95, 0xFFB7]),
            Some(0x67)
        );
        assert_eq!(vk_for_keysym_chunk(&[0x61, 0x41]), Some(0x41)); // [a, A]
        assert_eq!(vk_for_keysym_chunk(&[0x31, 0x21]), Some(0x31)); // [1, !]
        assert_eq!(vk_for_keysym_chunk(&[0, 0, 0xFFB0]), Some(0x60));
        assert_eq!(vk_for_keysym_chunk(&[0xFE03, 0]), Some(0xA5)); // ISO_Level3_Shift = AltGr
        assert_eq!(vk_for_keysym_chunk(&[]), None);
        // AltGr key: many layouts give the right-Alt keycode
        // ISO_Level3_Shift as its first keysym instead of Alt_R.
        // It must still record (as VK_RMENU, like Windows) or every
        // AltGr chord loses its modifier.
        assert_eq!(keysym_to_vk(0xFE03), Some(0xA5));
        // The extra "<>" key (VK_OEM_102): unshifted keysym `less`
        // is first in its chunk ([less, greater, ...]).
        assert_eq!(vk_for_keysym_chunk(&[0x3C, 0x3E]), Some(0xE2));
        assert_eq!(vk_to_keysym(0xE2), Some(0x3C));
        assert!(vk_to_key(0xE2).is_some());
        // Select/Print/Execute/Help are selectable in the keyboard
        // dialog (KEY_NAMES) — they must inject on Linux, not no-op.
        for (vk, ks) in [
            (0x29, 0xFF60),
            (0x2A, 0xFF61),
            (0x2B, 0xFF62),
            (0x2F, 0xFF6A),
        ] {
            assert_eq!(vk_to_keysym(vk), Some(ks), "vk {vk:#x}");
            assert!(vk_to_key(vk).is_some(), "vk {vk:#x}");
            if vk != 0x2A {
                // Print shares the Print keysym with Snapshot; recording
                // canonicalizes it to Snapshot (0x2C), injection is what
                // must not no-op.
                assert_eq!(keysym_to_vk(ks), Some(vk), "keysym {ks:#x}");
            }
        }
        // VK_RMENU injection keysym follows the layout. The RALT
        // keycode's own identity wins: AltGr layouts put
        // ISO_Level3_Shift there, US layouts Alt_R — even though a
        // US keymap also contains ISO_Level3_Shift on the virtual
        // LVL3 keycode (preferring it would break US Alt shortcuts).
        assert_eq!(rmenu_keysym(Some(0xFE03), false, true), 0xFE03);
        assert_eq!(rmenu_keysym(Some(0xFFEA), true, true), 0xFFEA);
        // Off-evdev keycodes: a real Alt_R in Mod1 means US-style;
        // no Alt_R but a level3 keysym means AltGr.
        assert_eq!(rmenu_keysym(None, true, true), 0xFFEA);
        assert_eq!(rmenu_keysym(None, false, true), 0xFE03);
        assert_eq!(rmenu_keysym(None, false, false), 0xFFEA);
        assert_eq!(keysym_to_vk(0x21), None); // '!' shifted: base key wins
        assert_eq!(keysym_to_vk(0), None); // NoSymbol
                                           // Media VKs round-trip through their XF86 keysyms (portal
                                           // injection + X11 recording both use the pair).
        for vk in [0xAD, 0xAE, 0xAF, 0xB0, 0xB1, 0xB2, 0xB3, 0x0C, 0x6C] {
            let ks = vk_to_keysym(vk).unwrap();
            assert_eq!(keysym_to_vk(ks), Some(vk), "vk {vk:#x}");
        }
        // VK_SEPARATOR is the numpad comma key: X11 injection must
        // send KP_Separator like the portal path, not the main
        // keyboard's comma (a different physical key — and one
        // whose meaning changes under a held Shift).
        assert_eq!(vk_to_key(0x6C), Some(Key::Other(0xFFAC)));
        // Browser/launch VKs (166-172, 180-183) are named keys a
        // Windows-recorded macro can carry (`Keyboard : BrowserBack`)
        // and the keyboard dialog accepts them via keycode entry —
        // they must inject AND record on Linux like the media keys,
        // not silently no-op / drop. XF86 keysyms per XF86keysym.h;
        // LaunchApplication1/2 are the MyComputer/Calculator keys.
        for (vk, ks) in [
            (0xA6, 0x1008FF26), // BrowserBack -> XF86Back
            (0xA7, 0x1008FF27), // BrowserForward -> XF86Forward
            (0xA8, 0x1008FF29), // BrowserRefresh -> XF86Refresh
            (0xA9, 0x1008FF28), // BrowserStop -> XF86Stop
            (0xAA, 0x1008FF1B), // BrowserSearch -> XF86Search
            (0xAB, 0x1008FF30), // BrowserFavorites -> XF86Favorites
            (0xAC, 0x1008FF18), // BrowserHome -> XF86HomePage
            (0xB4, 0x1008FF19), // LaunchMail -> XF86Mail
            (0xB5, 0x1008FF32), // SelectMedia -> XF86AudioMedia
            (0xB6, 0x1008FF33), // LaunchApplication1 -> XF86MyComputer
            (0xB7, 0x1008FF1D), // LaunchApplication2 -> XF86Calculator
        ] {
            assert_eq!(vk_to_keysym(vk), Some(ks), "vk {vk:#x}");
            assert_eq!(vk_to_key(vk), Some(Key::Other(ks)), "vk {vk:#x}");
            assert_eq!(keysym_to_vk(ks), Some(vk), "keysym {ks:#x}");
        }
        // IME mode VKs inject and record through the X11
        // Hangul/Henkan keysyms instead of no-oping.
        for (vk, ks) in [
            (0x15, 0xFF31), // Kana/Hangul
            (0x17, 0xFF38), // Junja
            (0x18, 0xFF33), // Final
            (0x19, 0xFF34), // Hanja/Kanji
            (0x1C, 0xFF23), // IMEConvert -> Henkan
            (0x1D, 0xFF22), // IMENonconvert -> Muhenkan
            (0x1E, 0xFF21), // IMEAccept -> Kanji
            (0x1F, 0xFF2A), // IMEModeChange -> Zenkaku_Hankaku
        ] {
            assert_eq!(vk_to_keysym(vk), Some(ks), "vk {vk:#x}");
            assert_eq!(vk_to_key(vk), Some(Key::Other(ks)), "vk {vk:#x}");
            assert_eq!(keysym_to_vk(ks), Some(vk), "keysym {ks:#x}");
        }
        assert_eq!(keysym_to_vk(0xFF27), Some(0x15)); // Hiragana_Katakana -> VK_KANA
    }

    #[test]
    fn hotkey_mods_mask_mapping() {
        use crate::primitives::HotkeyModifiers as M;
        assert_eq!(hotkey_mods_to_x11_mask(M::NONE), 0);
        assert_eq!(hotkey_mods_to_x11_mask(M::ALT), 8);
        assert_eq!(hotkey_mods_to_x11_mask(M::CONTROL), 4);
        assert_eq!(hotkey_mods_to_x11_mask(M::SHIFT), 1);
        assert_eq!(hotkey_mods_to_x11_mask(M::WIN), 64);
        assert_eq!(hotkey_mods_to_x11_mask(M(1 | 2 | 4 | 8)), 8 | 4 | 1 | 64);
        assert_eq!(hotkey_mods_to_x11_mask(M(300)), 1 | 64); // unknown bits dropped, Shift+Win kept
    }

    #[test]
    fn blockable_device_selection() {
        // Physical slaves + floating slaves block; masters never
        // (they aggregate the XTEST injection path).
        assert!(blockable_device(3, true, b"Logitech USB Mouse"));
        assert!(blockable_device(4, true, b"AT Translated Set 2 keyboard"));
        assert!(blockable_device(5, true, b"Wacom Pen"));
        assert!(!blockable_device(1, true, b"Virtual core pointer"));
        assert!(!blockable_device(2, true, b"Virtual core keyboard"));
        // Our own synthetic path stays live, like SendInput under
        // Win32 BlockInput.
        assert!(!blockable_device(3, true, b"Virtual core XTEST pointer"));
        assert!(!blockable_device(4, true, b"Virtual core XTEST keyboard"));
        assert!(!blockable_device(4, true, b"xtest clone"));
        // Disabled devices generate nothing; grabbing one could
        // only fail the whole block.
        assert!(!blockable_device(3, false, b"Logitech USB Mouse"));
        assert!(!blockable_device(0, true, b"mystery"));
        assert!(!blockable_device(6, true, b"future type"));
    }

    #[test]
    fn block_grab_mask_covers_input_classes() {
        let mask = block_grab_mask();
        for bit in [2, 3, 4, 5, 6, 18, 19, 20] {
            assert!(mask & (1 << bit) != 0, "XI event bit {bit} selected");
        }
        // Raw/hierarchy bits are not grab-report classes.
        assert_eq!(mask & (1 << 11), 0);
        assert_eq!(mask & (1 << 13), 0);
    }

    #[test]
    fn deliver_captured_gate_and_force() {
        use std::sync::atomic::AtomicBool;
        let seen = std::sync::Mutex::new(Vec::new());
        let handler = |ev: LinuxRecordedEvent, _event_ms: i64| seen.lock().unwrap().push(ev);
        let ev = LinuxRecordedEvent::Key {
            vk: 0x41,
            down: true,
        };
        // No gate (watch_any_input): everything delivers.
        deliver_captured(&handler, None, false, ev, 0);
        // Closed gate (paused/stopped): normal delivery drops,
        // drain/stop force-delivery still lands — the queued
        // pause/stop trigger must reach the trim.
        let gate = AtomicBool::new(false);
        deliver_captured(&handler, Some(&gate), false, ev, 0);
        deliver_captured(&handler, Some(&gate), true, ev, 0);
        gate.store(true, Ordering::SeqCst);
        deliver_captured(&handler, Some(&gate), false, ev, 0);
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn capture_pairing_drops_releases_without_delivered_press() {
        // Orphan releases: pressed before capture started, so no
        // press was ever seen — the release must not record.
        let mut p = CapturePairing::new(true);
        assert!(!p.key_release(38, 0x41)); // A up, never down
        assert!(!p.button_release(1)); // left up, never down

        // Press while paused (gate closed, not delivered), release
        // after resume: still an orphan in the recorded stream.
        p.key_press(38, 0x41, false);
        assert!(!p.key_release(38, 0x41));
        assert!(!p.button_press(1, false));
        assert!(!p.button_release(1));

        // Normal pair, with auto-repeat downs in between.
        p.key_press(38, 0x41, true);
        p.key_press(38, 0x41, true); // repeat
        assert!(p.key_release(38, 0x41));
        assert!(!p.key_release(38, 0x41)); // second up is an orphan
        assert!(p.button_press(1, true));
        assert!(p.button_release(1));

        // Press delivered before a pause, repeat press dropped by
        // the closed gate, release after resume: pairs with the
        // recorded down.
        p.key_press(50, 0xA0, true); // Shift down recorded
        p.key_press(50, 0xA0, false); // repeat while paused
        assert!(p.key_release(50, 0xA0));

        // Two keycodes sharing one VK (Return / KP_Enter): one
        // recorded down stream, the up waits for both releases.
        p.key_press(36, 0x0D, true);
        p.key_press(104, 0x0D, true);
        assert!(!p.key_release(36, 0x0D));
        assert!(p.key_release(104, 0x0D));

        // Side-button chord: 8 and 9 record as the same code
        // pair, so the chord is one down/up pair, not
        // down,down,up,up with a trailing orphan.
        assert!(p.button_press(8, true));
        assert!(!p.button_press(9, true));
        assert!(!p.button_release(8));
        assert!(p.button_release(9));

        // No gate (watch_any_input): pairing disabled, a release
        // of a button held before the watch still counts.
        let mut watch = CapturePairing::new(false);
        assert!(watch.key_release(38, 0x41));
        assert!(watch.button_release(1));
        assert!(watch.button_press(8, true));
        assert!(watch.button_press(9, true));
    }

    /// A button/key pressed before recording started and released
    /// during it must not deliver an orphan release; a normal
    /// click/keypress afterwards still pairs.
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_orphan_release`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_orphan_release_not_delivered() {
        use std::sync::mpsc;
        use std::time::Duration;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        host.set_cursor_pos(200, 150);
        // Press and hold before the recorder exists.
        host.send_mouse_button(MouseEventCodes::LeftButtonDown, 0);
        host.send_key(0x41, KeyboardEventType::KeyDown);
        std::thread::sleep(Duration::from_millis(50));
        let (tx, rx) = mpsc::channel::<LinuxRecordedEvent>();
        let mut recorder = LinuxInputRecorder::new();
        recorder.set_accepting_flag(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        )));
        recorder.set_event_handler(move |ev, _event_ms| {
            let _ = tx.send(ev);
        });
        assert!(recorder.start(), "capture must start under Xvfb");
        std::thread::sleep(Duration::from_millis(50));
        // Release the pre-held button/key, then a genuine click
        // and keypress.
        host.send_mouse_button(MouseEventCodes::LeftButtonUp, 0);
        host.send_key(0x41, KeyboardEventType::KeyUp);
        std::thread::sleep(Duration::from_millis(100));
        host.send_mouse_button(MouseEventCodes::Click, 0);
        host.send_key(0x42, KeyboardEventType::KeyPress); // B
        std::thread::sleep(Duration::from_millis(200));
        recorder.stop();
        let seen: Vec<LinuxRecordedEvent> = rx.try_iter().collect();
        let count = |want: LinuxRecordedEvent| seen.iter().filter(|e| **e == want).count();
        assert_eq!(
            seen.iter()
                .filter(|e| matches!(
                    e,
                    LinuxRecordedEvent::MouseButton {
                        code: MouseEventCodes::LeftButtonUp,
                        ..
                    }
                ))
                .count(),
            1,
            "only the genuine click's release may deliver: {seen:?}"
        );
        assert_eq!(
            count(LinuxRecordedEvent::Key {
                vk: 0x41,
                down: false
            }),
            0,
            "orphan A release must not deliver: {seen:?}"
        );
        assert_eq!(
            count(LinuxRecordedEvent::Key {
                vk: 0x42,
                down: true
            }),
            1,
            "genuine B press must deliver: {seen:?}"
        );
        assert_eq!(
            count(LinuxRecordedEvent::Key {
                vk: 0x42,
                down: false
            }),
            1,
            "genuine B release must pair: {seen:?}"
        );
    }

    #[test]
    fn server_clock_maps_wrapping_server_time() {
        let mut clock = ServerClock::default();
        let t0 = clock.map(u32::MAX - 10);
        // Deltas survive the u32 wrap; stamps stay monotonic.
        assert_eq!(clock.map(u32::MAX - 5) - t0, 5);
        assert_eq!(clock.map(4) - t0, 15);
        assert_eq!(clock.map(104) - t0, 115);
    }

    #[test]
    fn linux_button_event_mapping() {
        use LinuxRecordedEvent as E;
        use MouseEventCodes as C;
        assert_eq!(
            linux_button_event(1, true, 5, 6),
            Some(E::MouseButton {
                code: C::LeftButtonDown,
                x: 5,
                y: 6
            })
        );
        assert_eq!(
            linux_button_event(3, false, 5, 6),
            Some(E::MouseButton {
                code: C::RightButtonUp,
                x: 5,
                y: 6
            })
        );
        assert_eq!(
            linux_button_event(4, true, 5, 6),
            Some(E::Scroll {
                delta: 120,
                horizontal: false,
                x: 5,
                y: 6
            })
        );
        assert_eq!(
            linux_button_event(5, true, 5, 6),
            Some(E::Scroll {
                delta: -120,
                horizontal: false,
                x: 5,
                y: 6
            })
        );
        assert_eq!(linux_button_event(4, false, 5, 6), None); // wheel release is not a scroll
        assert_eq!(
            linux_button_event(8, true, 5, 6),
            Some(E::MouseButton {
                code: C::Other(523),
                x: 5,
                y: 6
            })
        );
        assert_eq!(linux_button_event(42, true, 5, 6), None);
    }

    /// Real X11 capture/hotkey/watch round-trip — synthetic XTEST
    /// injection (via the host itself) must be received by the
    /// Stop must drain input already queued by the X server before
    /// the capture thread exits — the stop-triggering click/key is
    /// exactly that tail event, and the UI trim that follows stop
    /// assumes it was delivered (otherwise the trim eats an earlier
    /// legitimate command). Inject then stop immediately, repeatedly:
    /// every iteration must still deliver the click down+up.
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_stop_drains`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_stop_drains_queued_input() {
        use std::sync::mpsc;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        host.set_cursor_pos(200, 150);
        for iter in 0..10 {
            let (tx, rx) = mpsc::channel::<LinuxRecordedEvent>();
            let mut recorder = LinuxInputRecorder::new();
            recorder.set_event_handler(move |ev, _event_ms| {
                let _ = tx.send(ev);
            });
            assert!(recorder.start(), "capture must start under Xvfb");
            host.send_mouse_button(MouseEventCodes::Click, 0);
            // No settle sleep: stop races the capture thread's poll,
            // like a strip Stop click racing its own raw events.
            recorder.stop();
            let seen: Vec<LinuxRecordedEvent> = rx.try_iter().collect();
            assert!(
                seen.iter().any(|e| matches!(
                    e,
                    LinuxRecordedEvent::MouseButton {
                        code: MouseEventCodes::LeftButtonDown,
                        ..
                    }
                )) && seen.iter().any(|e| matches!(
                    e,
                    LinuxRecordedEvent::MouseButton {
                        code: MouseEventCodes::LeftButtonUp,
                        ..
                    }
                )),
                "iter {iter}: queued click lost on stop: {seen:?}"
            );
        }
    }

    /// Stop while PAUSED must not deliver input queued during the
    /// pause: the stop drain bypasses the accepting gate (for the
    /// stop-trigger tail), and the UI skips the trim when paused —
    /// so a backlog of paused input (held-key auto-repeat, fast
    /// typing right before the abort chord) would land in the
    /// macro untrimmed. Gate closed + flooded queue + discard stop
    /// must deliver nothing.
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_stop_while_paused`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_stop_while_paused_discards_queued_input() {
        use std::sync::mpsc;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        host.set_cursor_pos(200, 150);
        let (tx, rx) = mpsc::channel::<LinuxRecordedEvent>();
        let mut recorder = LinuxInputRecorder::new();
        // Paused session: the accepting gate is closed.
        recorder.set_accepting_flag(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )));
        recorder.set_event_handler(move |ev, _event_ms| {
            let _ = tx.send(ev);
        });
        assert!(recorder.start(), "capture must start under Xvfb");
        // Flood the server queue faster than the capture thread's
        // per-event pointer round-trips can drain it, then stop
        // immediately — a backlog is still queued at stop.
        for _ in 0..200 {
            host.send_mouse_button(MouseEventCodes::Click, 0);
        }
        recorder.stop_discard_queued();
        let seen: Vec<LinuxRecordedEvent> = rx.try_iter().collect();
        assert!(
            seen.is_empty(),
            "paused input delivered on stop: {} events, first {:?}",
            seen.len(),
            seen.first()
        );
    }

    /// A key release is held ~30 ms by the auto-repeat fold before
    /// delivery; its stamp must still be the release's own server
    /// time, not delivery time — otherwise every recorded keyup
    /// DELAY absorbs the fold hold and the next event's DELAY
    /// shrinks by the same amount.
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_keyup_stamp`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_keyup_stamp_is_release_time_not_delivery() {
        use std::sync::mpsc;
        use std::time::Duration;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        let (tx, rx) = mpsc::channel::<(LinuxRecordedEvent, i64, i64)>();
        let mut recorder = LinuxInputRecorder::new();
        recorder.set_event_handler(move |ev, event_ms| {
            let _ = tx.send((ev, event_ms, monotonic_tick_ms()));
        });
        assert!(recorder.start(), "capture must start under Xvfb");
        std::thread::sleep(Duration::from_millis(50));
        host.send_key(0x41, KeyboardEventType::KeyPress); // A down+up
        let mut down = None;
        let mut up = None;
        while up.is_none() {
            let (ev, event_ms, delivered_ms) =
                rx.recv_timeout(Duration::from_secs(5)).expect("key events");
            match ev {
                LinuxRecordedEvent::Key {
                    vk: 0x41,
                    down: true,
                } => down = Some((event_ms, delivered_ms)),
                LinuxRecordedEvent::Key {
                    vk: 0x41,
                    down: false,
                } => up = Some((event_ms, delivered_ms)),
                _ => {}
            }
        }
        recorder.stop();
        let (down_ms, _) = down.expect("keydown delivered");
        let (up_ms, up_delivered_ms) = up.expect("keyup delivered");
        assert!(
            up_delivered_ms - up_ms >= 15,
            "keyup stamp {up_ms} should predate fold-delayed delivery {up_delivered_ms}"
        );
        assert!(
            (0..25).contains(&(up_ms - down_ms)),
            "down->up event gap {} ms should be the real press duration",
            up_ms - down_ms
        );
    }

    /// XInput2 raw capture, the XGrabKey hotkey must fire and
    /// conflict honestly, and `watch_any_input` must fire once:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_x11_capture_hotkey`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_capture_hotkey_watch_round_trip() {
        use crate::primitives::HotkeyModifiers as M;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();

        // --- recording capture ---
        let (tx, rx) = mpsc::channel::<LinuxRecordedEvent>();
        let mut recorder = LinuxInputRecorder::new();
        recorder.set_event_handler(move |ev, _event_ms| {
            let _ = tx.send(ev);
        });
        assert!(
            recorder.start(),
            "XInput2 raw capture must start under Xvfb"
        );
        host.set_cursor_pos(200, 150);
        std::thread::sleep(Duration::from_millis(50));
        host.send_key(0x41, KeyboardEventType::KeyPress); // A
        host.send_mouse_button(MouseEventCodes::Click, 0);
        host.send_mouse_button(MouseEventCodes::Wheel, 120);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen: Vec<LinuxRecordedEvent> = Vec::new();
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(ev) => {
                    seen.push(ev);
                    let has = |want: LinuxRecordedEvent| seen.contains(&want);
                    if has(LinuxRecordedEvent::Key {
                        vk: 0x41,
                        down: true,
                    }) && has(LinuxRecordedEvent::Key {
                        vk: 0x41,
                        down: false,
                    }) && seen.iter().any(|e| {
                        matches!(
                            e,
                            LinuxRecordedEvent::MouseButton {
                                code: MouseEventCodes::LeftButtonDown,
                                x: 200,
                                y: 150
                            }
                        )
                    }) && seen.iter().any(|e| {
                        matches!(
                            e,
                            LinuxRecordedEvent::MouseButton {
                                code: MouseEventCodes::LeftButtonUp,
                                ..
                            }
                        )
                    }) && seen.iter().any(|e| {
                        matches!(
                            e,
                            LinuxRecordedEvent::Scroll {
                                delta: 120,
                                horizontal: false,
                                ..
                            }
                        )
                    }) && seen
                        .iter()
                        .any(|e| matches!(e, LinuxRecordedEvent::MouseMove { x: 200, y: 150 }))
                    {
                        break;
                    }
                }
                Err(_) => {}
            }
        }
        recorder.stop();
        assert!(
            seen.contains(&LinuxRecordedEvent::Key {
                vk: 0x41,
                down: true
            }),
            "key down captured: {seen:?}"
        );
        assert!(
            seen.contains(&LinuxRecordedEvent::Key {
                vk: 0x41,
                down: false
            }),
            "key up captured: {seen:?}"
        );
        assert!(
            seen.iter().any(|e| matches!(
                e,
                LinuxRecordedEvent::MouseButton {
                    code: MouseEventCodes::LeftButtonDown,
                    x: 200,
                    y: 150
                }
            )),
            "click at cursor captured: {seen:?}"
        );
        assert!(
            seen.iter().any(|e| matches!(
                e,
                LinuxRecordedEvent::Scroll {
                    delta: 120,
                    horizontal: false,
                    ..
                }
            )),
            "wheel captured: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|e| matches!(e, LinuxRecordedEvent::MouseMove { x: 200, y: 150 })),
            "motion captured: {seen:?}"
        );

        // --- global hotkey (Shift+Alt+F9; Ctrl+Alt+F9 is the X
        // server's VT-switch chord and is swallowed by design) ---
        let (htx, hrx) = mpsc::channel::<()>();
        assert!(
            host.try_register_hotkey(
                0x78,
                M(1 | 4),
                Box::new(move || {
                    let _ = htx.send(());
                })
            ),
            "hotkey grab must succeed"
        );
        // Duplicate in the same host and a second host grabbing the
        // same chord must both fail (BadAccess), like RegisterHotKey.
        assert!(!host.try_register_hotkey(0x78, M(1 | 4), Box::new(|| {})));
        let host2 = LinuxHost::new();
        assert!(
            !host2.try_register_hotkey(0x78, M(1 | 4), Box::new(|| {})),
            "conflicting grab must fail"
        );
        // Inject the chord with direct XTEST fake input on the
        // real keycodes: enigo remaps spare keycodes for some keys
        // (and replays held modifiers around the remap), which
        // would not exercise the passive grab the way a physical
        // keyboard does.
        let press_chord = || {
            use x11rb::protocol::xtest::ConnectionExt as _;
            let (conn, screen_num) = x11rb::connect(None).unwrap();
            let root = conn.setup().roots[screen_num].root;
            let keymap = fetch_keymap(&conn).unwrap();
            let fake = |type_: u8, vk: i32| {
                conn.xtest_fake_input(type_, keymap.keycode_for_vk(vk).unwrap(), 0, root, 0, 0, 0)
                    .unwrap();
            };
            fake(x11rb::protocol::xproto::KEY_PRESS_EVENT, 0xA0); // LShift
            fake(x11rb::protocol::xproto::KEY_PRESS_EVENT, 0xA4); // LAlt
            fake(x11rb::protocol::xproto::KEY_PRESS_EVENT, 0x78); // F9
            fake(x11rb::protocol::xproto::KEY_RELEASE_EVENT, 0x78);
            fake(x11rb::protocol::xproto::KEY_RELEASE_EVENT, 0xA4);
            fake(x11rb::protocol::xproto::KEY_RELEASE_EVENT, 0xA0);
            conn.flush().unwrap();
        };
        press_chord();
        hrx.recv_timeout(Duration::from_secs(5))
            .expect("hotkey callback must fire");
        host.unregister_hotkey(0x78, M(1 | 4));
        std::thread::sleep(Duration::from_millis(100));
        press_chord();
        assert!(
            hrx.recv_timeout(Duration::from_millis(400)).is_err(),
            "unregistered hotkey must not fire"
        );

        // --- watch_any_input ---
        let (wtx, wrx) = mpsc::channel::<()>();
        let watch = host.watch_any_input(Box::new(move || {
            let _ = wtx.send(());
        }));
        assert!(watch.is_some(), "watch must install under Xvfb");
        host.send_key(0x42, KeyboardEventType::KeyPress); // B
        wrx.recv_timeout(Duration::from_secs(5))
            .expect("watch callback must fire");
        drop(watch);
    }

    #[test]
    fn clipboard_helper_retry_cooldown() {
        let now = std::time::Instant::now();
        assert!(clipboard_helper_retry_allowed(None, now));
        assert!(!clipboard_helper_retry_allowed(Some(now), now));
        assert!(!clipboard_helper_retry_allowed(
            Some(now - CLIPBOARD_HELPER_RETRY_COOLDOWN / 2),
            now
        ));
        assert!(clipboard_helper_retry_allowed(
            Some(now - CLIPBOARD_HELPER_RETRY_COOLDOWN),
            now
        ));
    }

    #[test]
    fn clipboard_helper_ready_timeout_scales_with_text_size() {
        use std::time::Duration;
        // Small writes keep the original budget; each 16 MiB of
        // text that must cross the helper's stdin pipe before it
        // can report ready adds a second, so a huge write is not
        // killed mid-transfer and demoted to in-process ownership
        // that vanishes on exit. The cap keeps a stuck helper
        // from stalling a macro without bound.
        assert_eq!(clipboard_helper_ready_timeout(0), Duration::from_secs(5));
        assert_eq!(
            clipboard_helper_ready_timeout(16 * 1024 * 1024 - 1),
            Duration::from_secs(5)
        );
        assert_eq!(
            clipboard_helper_ready_timeout(16 * 1024 * 1024),
            Duration::from_secs(6)
        );
        assert_eq!(
            clipboard_helper_ready_timeout(256 * 1024 * 1024),
            Duration::from_secs(21)
        );
        assert_eq!(
            clipboard_helper_ready_timeout(usize::MAX),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn clipboard_helper_exits_only_when_owner_changes() {
        // Still ours: keep serving. Replaced, cleared (NONE), or
        // the display stopped answering: exit without ever
        // re-asserting ownership over the newer copy.
        assert!(!clipboard_helper_owner_gone(42, Some(42)));
        assert!(clipboard_helper_owner_gone(42, Some(43)));
        assert!(clipboard_helper_owner_gone(
            42,
            Some(u32::from(AtomEnum::NONE))
        ));
        assert!(clipboard_helper_owner_gone(42, None));
    }

    /// The helper serves from a single ownership assertion and
    /// exits when replaced, without restoring its text over the
    /// newer owner. Run alone under a virtual display (it owns
    /// the CLIPBOARD selection): `xvfb-run -a cargo test -p
    /// openrecorder-engine --lib -- --ignored --exact
    /// backends::linux::tests::clipboard_helper_serves_until_replaced`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn clipboard_helper_serves_until_replaced() {
        use std::time::Duration;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        // Larger than one drain chunk, so serving is exercised
        // through the INCR-capable read path too.
        let text = "h".repeat(200_000);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let serving = {
            let text = text.clone();
            std::thread::spawn(move || {
                serve_clipboard_text(text, || {
                    let _ = ready_tx.send(());
                    true
                })
            })
        };
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("helper must report ready");
        let host = LinuxHost::new();
        assert_eq!(
            host.clipboard_get_text_capped(text.len()),
            ClipboardTextRead::Text(Some(text.clone()))
        );
        // A newer owner takes the selection (raw window: a second
        // in-process clipboard would share the helper's owner
        // window and never look like a replacement).
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let win = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            &x11rb::protocol::xproto::CreateWindowAux::new(),
        )
        .unwrap();
        let clipboard_atom = conn
            .intern_atom(false, b"CLIPBOARD")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        conn.set_selection_owner(
            win,
            clipboard_atom,
            x11rb::protocol::xproto::Time::CURRENT_TIME,
        )
        .unwrap();
        conn.flush().unwrap();
        // The helper notices and exits on its own...
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !serving.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "helper must exit after replacement"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(serving.join().unwrap(), 0);
        // ...and its stale text does not come back: the raw owner
        // serves nothing, so the read is empty, never the helper's
        // text re-asserted over the replacement.
        assert_eq!(
            host.clipboard_get_text_capped(text.len()),
            ClipboardTextRead::Text(Some(String::new()))
        );
        conn.set_selection_owner(
            u32::from(AtomEnum::NONE),
            clipboard_atom,
            x11rb::protocol::xproto::Time::CURRENT_TIME,
        )
        .unwrap();
        conn.flush().unwrap();
    }

    #[test]
    fn degenerate_capture_rect_never_connects_or_establishes() {
        // Empty/inverted/overflow-inverted rects can never capture
        // (the X11, macOS and Windows captures all reject them
        // geometrically before any side effect). The Linux entry
        // point must do the same BEFORE connecting X11 (spurious
        // "capture unavailable" warning when headless) or
        // establishing the Wayland portal session (consent dialog
        // + PipeWire stream for a FIND/IF IMAGE region that can
        // never match; a denial there is cached).
        let host = LinuxHost::new();
        for rect in [
            Rect::new(10, 10, 10, 50),
            Rect::new(10, 10, 50, 10),
            Rect::new(50, 10, 10, 50),
            Rect::new(2_147_483_000, 0, -2_147_483_296, 50),
        ] {
            assert!(host.capture_screen_rgb24_located(rect).is_none(), "{rect:?}");
            assert!(host.capture_screen_rgb24(rect).is_none(), "{rect:?}");
        }
        assert!(host.x11.lock().unwrap().is_none(), "connected X11");
        assert!(host.portal.lock().unwrap().is_none(), "established portal");
        assert!(
            host.backend_warnings.lock().unwrap().is_empty(),
            "queued a capture warning"
        );
    }

    #[test]
    fn headless_degradation_is_safe_without_display() {
        // In CI / this VM there is no DISPLAY: every X11 op must be a
        // safe no-op / empty result, never a panic or hang. (If a
        // developer runs this on a real desktop the same calls are
        // harmless queries; injection calls are avoided here.)
        let host = LinuxHost::new();
        if std::env::var_os("DISPLAY").is_none() {
            assert_eq!(host.get_cursor_pos(), None);
            assert_eq!(host.screen_width(), 0);
            assert_eq!(host.screen_height(), 0);
            assert_eq!(host.clipboard_get_text(), None);
            assert!(!host.clipboard_try_set_text("x"));
            assert!(host.capture_screen_rgb24(Rect::new(0, 0, 10, 10)).is_none());
            assert!(host
                .capture_screen_rgb24_located(Rect::new(0, 0, 10, 10))
                .is_none());
            assert_eq!(host.get_pixel_rgb(0, 0), None);
            assert!(host.window_titles().is_empty());
            assert_eq!(host.foreground_window_title(), None);
            assert!(!host.window_exists("anything", false));
            assert_eq!(host.get_foreground_window_rect(), None);
            assert_eq!(host.foreground_window_rect_strict(), None);
            assert!(host.is_foreground_window_special());
            assert_eq!(host.window_info_by_title("anything"), None);
            host.close_window_by_title("anything", false);
            host.switch_to_window_by_title("anything", false);
            host.set_window_rect_by_title("anything", false, 0, Some(Rect::new(0, 0, 10, 10)));
            // Window ops without X11 warn (once) instead of silently
            // pretending the window moved.
            let warnings = host.backend_warnings.lock().unwrap();
            assert_eq!(
                warnings
                    .iter()
                    .filter(|w| w.contains("window operations"))
                    .count(),
                1,
                "warnings: {warnings:?}"
            );
            drop(warnings);
            host.send_key(0x41, KeyboardEventType::KeyPress);
            host.send_mouse_button(MouseEventCodes::Click, 0);
            host.set_cursor_pos(10, 10);
            // Capture/hotkey/watch must fail honestly, never pretend.
            assert!(!host.try_register_hotkey(
                0x78,
                crate::primitives::HotkeyModifiers(1 | 2),
                Box::new(|| {})
            ));
            host.unregister_hotkey(0x78, crate::primitives::HotkeyModifiers(1 | 2));
            host.unregister_hotkeys();
            assert!(host.watch_any_input(Box::new(|| {})).is_none());
            // BlockInput fails honestly; unblock is a no-op success.
            assert!(!host.block_input(true));
            assert!(host.block_input(false));
            let mut recorder = LinuxInputRecorder::new();
            assert!(!recorder.start());
            recorder.stop();
        }
        // Delegated real ops work regardless of display.
        assert!(!host.process_exists("zzz_no_such_process_zzz", false));
        assert!(host.tick_count() >= 0);
    }
    /// A clipboard that cannot be created on first use (X server not
    /// up yet at GUI autostart, XWayland socket appearing late) must
    /// not stay dead for the host's whole lifetime: the next
    /// clipboard command retries creation. Mutates `DISPLAY`, so run
    /// it alone: `xvfb-run -a cargo test -p openrecorder-engine
    /// --lib -- --ignored --exact
    /// backends::linux::tests::linux_clipboard_recovers_after_transient_display_failure`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); mutates DISPLAY, run alone"]
    fn linux_clipboard_recovers_after_transient_display_failure() {
        let real_display = std::env::var_os("DISPLAY").expect("DISPLAY required");
        // First use against a display with no server: no clipboard.
        std::env::set_var("DISPLAY", ":9876");
        let host = LinuxHost::new();
        assert_eq!(host.clipboard_get_text(), None);
        // The server appears; the same host must recover.
        std::env::set_var("DISPLAY", &real_display);
        assert!(host.clipboard_try_set_text("recovered-clipboard"));
        assert_eq!(
            host.clipboard_get_text().as_deref(),
            Some("recovered-clipboard")
        );
        host.clipboard_clear();
    }

    /// Clipboard, X11-capture and enigo connect failures each queue
    /// their own GUI warning: they used to share one stderr-only
    /// `Once`, so whichever failed first suppressed the other two
    /// for the whole process. Mutates `DISPLAY`, so run it alone
    /// under Xvfb like the recovery tests below.
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); mutates DISPLAY, run alone"]
    fn linux_connect_failures_queue_separate_gui_warnings() {
        let real_display = std::env::var_os("DISPLAY").expect("DISPLAY required");
        std::env::set_var("DISPLAY", ":9876");
        let host = LinuxHost::new();
        // Clipboard first — the old shared `Once` then swallowed
        // the capture and input warnings below.
        assert_eq!(host.clipboard_get_text(), None);
        assert!(host
            .capture_screen_rgb24_located(Rect::new(0, 0, 10, 10))
            .is_none());
        // The cursor query rides the capture connection (its
        // failure is the capture warning above); the injector
        // warning needs an injection call.
        assert_eq!(host.get_cursor_pos(), None);
        host.set_cursor_pos(10, 10);
        // Repeats retry the connect but must not re-warn.
        assert_eq!(host.clipboard_get_text(), None);
        assert!(host
            .capture_screen_rgb24_located(Rect::new(0, 0, 10, 10))
            .is_none());
        assert_eq!(host.get_cursor_pos(), None);
        host.set_cursor_pos(10, 10);
        std::env::set_var("DISPLAY", &real_display);
        let warnings = drain_warnings(&host);
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        for needle in [
            "Linux clipboard unavailable",
            "Linux screen-capture commands will be no-ops",
            "Linux input injection, cursor and screen-size commands will be no-ops",
        ] {
            assert!(
                warnings.iter().any(|w| w.contains(needle)),
                "missing {needle:?} in {warnings:?}"
            );
        }
        assert!(drain_warnings(&host).is_empty());
    }

    /// Same transient-failure recovery for the injector (enigo),
    /// the capture/window connection (x11rb) and the hotkey
    /// thread: a host first touched before the X server/XWayland
    /// socket is ready (GUI autostart) must not stay dead for
    /// injection, cursor, screen size, capture and hotkeys for
    /// the process's lifetime. Mutates `DISPLAY`, so run it
    /// alone: `xvfb-run -a cargo test -p openrecorder-engine
    /// --lib -- --ignored --exact
    /// backends::linux::tests::linux_host_recovers_after_transient_display_failure`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); mutates DISPLAY, run alone"]
    fn linux_host_recovers_after_transient_display_failure() {
        use crate::primitives::HotkeyModifiers as M;
        let real_display = std::env::var_os("DISPLAY").expect("DISPLAY required");
        // First use against a display with no server: everything
        // X11-backed reports unavailable, honestly.
        std::env::set_var("DISPLAY", ":9876");
        let host = LinuxHost::new();
        let dead_width = host.screen_width();
        let dead_cursor = host.get_cursor_pos();
        let dead_capture = host.capture_screen_rgb24_located(Rect::new(0, 0, 10, 10));
        let dead_hotkey = host.try_register_hotkey(0x78, M(1 | 4), Box::new(|| {}));
        // The server appears; the same host must recover on every
        // path, not just the clipboard.
        std::env::set_var("DISPLAY", &real_display);
        assert_eq!(dead_width, 0);
        assert_eq!(dead_cursor, None);
        assert!(dead_capture.is_none());
        assert!(!dead_hotkey);
        assert!(host.screen_width() > 0, "screen size must recover");
        host.set_cursor_pos(123, 45);
        assert_eq!(host.get_cursor_pos(), Some((123, 45)));
        assert!(
            host.capture_screen_rgb24_located(Rect::new(0, 0, 10, 10))
                .is_some(),
            "capture must recover"
        );
        assert!(
            host.try_register_hotkey(0x78, M(1 | 4), Box::new(|| {})),
            "hotkey registration must recover"
        );
        host.unregister_hotkey(0x78, M(1 | 4));
    }

    /// Real X11 round-trip — run under a virtual display:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib -- --ignored linux_host_x11`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_host_x11_round_trip() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        assert!(host.screen_width() > 0, "main_display width");
        assert!(host.screen_height() > 0, "main_display height");
        host.set_cursor_pos(123, 45);
        assert_eq!(host.get_cursor_pos(), Some((123, 45)));
        assert!(host.clipboard_try_set_text("openrecorder-linux-test"));
        assert_eq!(
            host.clipboard_get_text().as_deref(),
            Some("openrecorder-linux-test")
        );
        host.clipboard_clear();
        // Empty-but-readable like Windows/macOS: a cleared (or
        // ownerless) clipboard reads `Some("")`, never `None` —
        // otherwise the TYPE TEXT snapshot is `Text(None)`, its
        // restore no-ops, and the typed text leaks into the
        // clipboard instead of the empty state coming back.
        assert_eq!(host.clipboard_get_text().as_deref(), Some(""));
        let snap = crate::clipboard::snapshot_all(&host);
        host.clipboard_set_text("typed-secret");
        crate::clipboard::restore(snap, &host);
        assert_eq!(host.clipboard_get_text().as_deref(), Some(""));
        // Injection calls must not panic/error out the host.
        host.send_key(0x41, KeyboardEventType::KeyPress);
        host.send_mouse_button(MouseEventCodes::Click, 0);
        host.send_mouse_button(MouseEventCodes::Wheel, 120);
        assert!(host.last_injected_input_ms() > 0 || host.tick_count() == 0);
    }

    /// Left-handed X11 pointer mapping (buttons 1<->3 swapped, what
    /// GNOME/KDE "left-handed" sets): `mouse_buttons_swapped` must
    /// report it, or a `Click` command injects physical button 1,
    /// which the server's mapping delivers as a right-click, and
    /// recording stores the primary button as `RightButtonDown`.
    /// Run alone (mutates the server-global mapping, restores it):
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux::tests::linux_mouse_buttons_swapped_reads_pointer_mapping`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); mutates pointer mapping, run alone"]
    fn linux_mouse_buttons_swapped_reads_pointer_mapping() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, _) = x11rb::connect(None).unwrap();
        let orig = conn.get_pointer_mapping().unwrap().reply().unwrap().map;
        assert!(orig.len() >= 3, "pointer mapping too short: {orig:?}");
        let host = LinuxHost::new();
        assert_eq!(
            host.mouse_buttons_swapped(),
            orig[0] == 3 && orig[2] == 1,
            "default mapping {orig:?}"
        );
        let mut swapped = orig.clone();
        swapped[0] = 3;
        swapped[2] = 1;
        conn.set_pointer_mapping(&swapped).unwrap().reply().unwrap();
        let swapped_seen = host.mouse_buttons_swapped();
        conn.set_pointer_mapping(&orig).unwrap().reply().unwrap();
        assert!(swapped_seen, "swapped mapping {swapped:?} not reported");
        assert_eq!(
            host.mouse_buttons_swapped(),
            orig[0] == 3 && orig[2] == 1,
            "restored mapping {orig:?}"
        );
    }

    /// Real X11 capture round-trip — paint a known colour and read
    /// it back: `xvfb-run -a cargo test -p openrecorder-engine --lib
    /// -- --ignored linux_host_x11_capture`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_host_x11_capture_round_trip() {
        use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        // Paint a solid red override-redirect window at (50,50).
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let screen = &conn.setup().roots[screen_num];
        // Full-red raw pixel for whatever depth the server runs
        // (0x00ff0000 at depth 24, 0xf800 at depth 16, ...).
        let red_pixel = visual_masks(screen, screen.root_depth, screen.root_visual)
            .map(|(r, _, _)| r)
            .unwrap_or(0x00ff_0000);
        let win = conn.generate_id().unwrap();
        conn.create_window(
            0,
            win,
            screen.root,
            50,
            50,
            40,
            40,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(red_pixel)
                .override_redirect(1),
        )
        .unwrap();
        conn.map_window(win).unwrap();
        // Round-trip a request so the map + background fill are done.
        conn.get_input_focus().unwrap().reply().unwrap();

        let host = LinuxHost::new();
        // Region capture: dims, origin, buffer size, known colour.
        let cap = host
            .capture_screen_rgb24_located(Rect::new(50, 50, 90, 90))
            .expect("capture painted window");
        assert_eq!((cap.origin_x, cap.origin_y), (50, 50));
        assert_eq!((cap.image.width, cap.image.height), (40, 40));
        assert_eq!(cap.image.rgb24.len(), 40 * 40 * 3);
        assert_eq!(&cap.image.rgb24[..3], [0xff, 0x00, 0x00]);
        // Single-pixel read agrees with the capture.
        assert_eq!(host.get_pixel_rgb(55, 55), Some(0x00ff_0000));
        // Plain capture of a fully on-screen rect works; a partially
        // off-screen one is refused (no shifted origin), while the
        // located variant reports the clamp.
        assert!(host
            .capture_screen_rgb24(Rect::new(50, 50, 90, 90))
            .is_some());
        assert!(host
            .capture_screen_rgb24(Rect::new(-10, 50, 90, 90))
            .is_none());
        let clamped = host
            .capture_screen_rgb24_located(Rect::new(-10, 50, 90, 90))
            .expect("clamped capture");
        assert_eq!((clamped.origin_x, clamped.image.width), (0, 90));
        // Fully off-screen / inverted: None, never fake black.
        assert!(host
            .capture_screen_rgb24_located(Rect::new(-100, -100, -1, -1))
            .is_none());
        assert!(host
            .capture_screen_rgb24(Rect::new(90, 90, 50, 50))
            .is_none());
        assert_eq!(host.get_pixel_rgb(-1, -1), None);
        assert_eq!(host.get_pixel_rgb(i32::MAX, i32::MAX), None);
        conn.destroy_window(win).unwrap();
    }

    /// Real X11 window-ops round-trip, both legs: no WM (Xvfb
    /// plain-X fallback) and a simulated EWMH WM (root properties
    /// + SubstructureRedirect selection on the test connection, so
    /// the client messages the host sends are received and
    /// asserted). `xvfb-run -a cargo test -p openrecorder-engine
    /// --lib -- --ignored linux_host_x11_window`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_host_x11_window_round_trip() {
        use x11rb::protocol::xproto::{
            ChangeWindowAttributesAux, CreateWindowAux, PropMode, WindowClass,
        };
        use x11rb::protocol::Event;
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let atom = |name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let set_prop32 = |window: u32, name: &str, values: &[u32]| {
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
            conn.change_property(
                PropMode::REPLACE,
                window,
                atom(name),
                AtomEnum::CARDINAL,
                32,
                values.len() as u32,
                &bytes,
            )
            .unwrap();
        };
        let set_title = |window: u32, name: &str, value: &str, type_: u32| {
            conn.change_property(
                PropMode::REPLACE,
                window,
                atom(name),
                type_,
                8,
                value.len() as u32,
                value.as_bytes(),
            )
            .unwrap();
        };
        let make_window = |x: i16, y: i16, w: u16, h: u16, override_redirect: bool| {
            let win = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(u32::from(override_redirect)),
            )
            .unwrap();
            conn.map_window(win).unwrap();
            win
        };
        // Drain pending events; return the next ClientMessage.
        let next_client_message = |conn: &RustConnection| {
            for _ in 0..200 {
                match conn.poll_for_event().unwrap() {
                    Some(Event::ClientMessage(e)) => return e,
                    Some(_) => continue,
                    None => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
            panic!("no ClientMessage received");
        };
        let sync = |conn: &RustConnection| {
            conn.get_input_focus().unwrap().reply().unwrap();
        };

        let alpha = make_window(10, 10, 100, 50, false);
        set_title(
            alpha,
            "WM_NAME",
            "Alpha Window",
            u32::from(AtomEnum::STRING),
        );
        let beta = make_window(200, 100, 120, 60, false);
        set_title(beta, "WM_NAME", "Beta WM Name", u32::from(AtomEnum::STRING));
        set_title(beta, "_NET_WM_NAME", "Beta Window", atom("UTF8_STRING"));
        let ghost = make_window(0, 300, 50, 50, true);
        set_title(
            ghost,
            "WM_NAME",
            "Ghost Window",
            u32::from(AtomEnum::STRING),
        );
        sync(&conn);

        let host = LinuxHost::new();
        // Enumeration (fallback): titled, mapped, non-override only;
        // _NET_WM_NAME beats WM_NAME.
        let titles = host.window_titles();
        assert!(titles.iter().any(|t| t == "Alpha Window"), "{titles:?}");
        assert!(titles.iter().any(|t| t == "Beta Window"), "{titles:?}");
        assert!(!titles.iter().any(|t| t == "Ghost Window"), "{titles:?}");
        assert!(host.window_exists("Alpha Window", false));
        assert!(host.window_exists("Alpha*", false));
        assert!(host.window_exists("^beta", true));
        // Lookahead patterns evaluate too (backtracking engine), like
        // CLOSE/SWITCH/MOVE and IF WINDOW IN FOCUS.
        assert!(host.window_exists("^(?=.*alpha).*", true));
        assert!(!host.window_exists("(", true), "invalid regex = false");
        assert!(!host.window_exists("No Such Window", false));

        // Foreground via input focus (no WM): title + exact rect.
        conn.set_input_focus(InputFocus::PARENT, beta, x11rb::CURRENT_TIME)
            .unwrap();
        sync(&conn);
        assert_eq!(
            host.foreground_window_title().as_deref(),
            Some("Beta Window")
        );
        assert_eq!(
            host.get_foreground_window_rect(),
            Some(Rect::new(200, 100, 320, 160))
        );
        assert_eq!(
            host.foreground_window_rect_strict(),
            Some(Some(Rect::new(200, 100, 320, 160)))
        );
        assert!(!host.is_foreground_window_special());
        assert_eq!(
            host.window_info_by_title("alpha window"),
            Some((0, Rect::new(10, 10, 110, 60)))
        );

        // Move/resize (fallback ConfigureWindow), then switch
        // (map/raise/focus), then close (WM_DELETE_WINDOW).
        host.set_window_rect_by_title("Alpha Window", false, 0, Some(Rect::new(30, 40, 230, 140)));
        sync(&conn);
        assert_eq!(
            host.window_info_by_title("Alpha Window"),
            Some((0, Rect::new(30, 40, 230, 140)))
        );
        host.switch_to_window_by_title("Alpha Window", false);
        sync(&conn);
        assert_eq!(
            conn.get_input_focus().unwrap().reply().unwrap().focus,
            alpha
        );
        host.close_window_by_title("Beta Window", false);
        let msg = next_client_message(&conn);
        assert_eq!(msg.window, beta);
        assert_eq!(msg.type_, atom("WM_PROTOCOLS"));
        assert_eq!(msg.data.as_data32()[0], atom("WM_DELETE_WINDOW"));

        // Minimize without a WM unmaps.
        host.set_window_rect_by_title("Alpha Window", false, 1, None);
        sync(&conn);
        let attrs = conn.get_window_attributes(alpha).unwrap().reply().unwrap();
        assert_eq!(attrs.map_state, MapState::UNMAPPED);
        conn.map_window(alpha).unwrap();
        sync(&conn);

        // Simulate an EWMH WM: supporting-check window, client
        // list, active window, and this connection selecting
        // SubstructureRedirect on root to receive requests.
        // A second "Alpha Window" mapped after alpha: _NET_CLIENT_LIST
        // is mapping order ([alpha, beta, gamma]), but the stacking
        // order puts alpha on top ([gamma, beta, alpha] bottom-to-top).
        // Title matching must pick the topmost same-titled window
        // (alpha), not the most recently mapped one (gamma).
        let gamma = make_window(400, 300, 80, 40, false);
        set_title(
            gamma,
            "WM_NAME",
            "Alpha Window",
            u32::from(AtomEnum::STRING),
        );
        let wm_check = make_window(0, 0, 1, 1, true);
        set_prop32(wm_check, "_NET_SUPPORTING_WM_CHECK", &[wm_check]);
        set_prop32(root, "_NET_SUPPORTING_WM_CHECK", &[wm_check]);
        set_prop32(root, "_NET_CLIENT_LIST", &[alpha, beta, gamma]);
        set_prop32(root, "_NET_CLIENT_LIST_STACKING", &[gamma, beta, alpha]);
        set_prop32(root, "_NET_ACTIVE_WINDOW", &[beta]);
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap();
        sync(&conn);
        // _NET_ACTIVE_WINDOW wins over the input focus (alpha).
        assert_eq!(
            host.foreground_window_title().as_deref(),
            Some("Beta Window")
        );
        let titles = host.window_titles();
        assert_eq!(titles, ["Alpha Window", "Beta Window", "Alpha Window"]);

        host.close_window_by_title("Alpha Window", false);
        let msg = next_client_message(&conn);
        assert_eq!((msg.window, msg.type_), (alpha, atom("_NET_CLOSE_WINDOW")));
        host.set_window_rect_by_title("Alpha Window", false, 2, None);
        let msg = next_client_message(&conn);
        assert_eq!((msg.window, msg.type_), (alpha, atom("_NET_WM_STATE")));
        assert_eq!(msg.data.as_data32()[0], 1, "add maximized");
        host.set_window_rect_by_title("Alpha Window", false, 0, Some(Rect::new(5, 6, 105, 56)));
        // Normal-state leg sends two _NET_WM_STATE removes first.
        let _ = next_client_message(&conn);
        let _ = next_client_message(&conn);
        let msg = next_client_message(&conn);
        assert_eq!(
            (msg.window, msg.type_),
            (alpha, atom("_NET_MOVERESIZE_WINDOW"))
        );
        assert_eq!(msg.data.as_data32()[1..], [5, 6, 100, 50]);
        host.switch_to_window_by_title("Beta Window", false);
        let msg = next_client_message(&conn);
        assert_eq!((msg.window, msg.type_), (beta, atom("_NET_ACTIVE_WINDOW")));

        // Clean up the simulated WM so other tests see a bare X.
        for name in [
            "_NET_SUPPORTING_WM_CHECK",
            "_NET_CLIENT_LIST",
            "_NET_CLIENT_LIST_STACKING",
            "_NET_ACTIVE_WINDOW",
        ] {
            conn.delete_property(root, atom(name)).unwrap();
        }
        for win in [alpha, beta, gamma, ghost, wm_check] {
            conn.destroy_window(win).unwrap();
        }
        sync(&conn);
    }

    /// Real X11 block_input round-trip: physical slave devices are
    /// grabbed (a second client cannot grab them), the XTEST
    /// slaves stay free and the macro's own injection still reaches
    /// a focused window while blocked, and release restores
    /// grabbability: `xvfb-run -a cargo test -p openrecorder-engine
    /// --lib -- --ignored linux_x11_block_input`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run)"]
    fn linux_x11_block_input_round_trip() {
        use std::time::{Duration, Instant};
        use x11rb::protocol::xinput::{ConnectionExt as _, GrabOwner};
        use x11rb::protocol::xproto::{
            CreateWindowAux, EventMask, GrabMode, GrabStatus, WindowClass,
        };
        use x11rb::protocol::Event;

        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let host = LinuxHost::new();
        // Unconditional C# BlockInput(false) with nothing blocked.
        assert!(host.block_input(false));

        let (conn, screen_num) = x11rb::connect(None).unwrap();
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let devices = conn
            .xinput_xi_query_device(0u16)
            .unwrap()
            .reply()
            .unwrap()
            .infos;
        let physical: Vec<u16> = devices
            .iter()
            .filter(|d| blockable_device(u16::from(d.type_), d.enabled, &d.name))
            .map(|d| d.deviceid)
            .collect();
        let xtest: Vec<u16> = devices
            .iter()
            .filter(|d| {
                matches!(u16::from(d.type_), 3..=5)
                    && String::from_utf8_lossy(&d.name).contains("XTEST")
            })
            .map(|d| d.deviceid)
            .collect();
        assert!(!physical.is_empty(), "Xvfb exposes physical-like slaves");
        assert!(!xtest.is_empty(), "Xvfb exposes XTEST slaves");

        let try_grab = |id: u16| -> GrabStatus {
            conn.xinput_xi_grab_device(
                root,
                x11rb::CURRENT_TIME,
                0u32,
                id,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                GrabOwner::from(false),
                &[block_grab_mask()],
            )
            .unwrap()
            .reply()
            .unwrap()
            .status
        };

        assert!(host.block_input(true), "block must succeed under Xvfb");
        assert!(host.block_input(true), "re-block is idempotent");
        // Physical devices are now grabbed by the host: this second
        // client is refused, so their events cannot reach apps.
        for id in &physical {
            assert_eq!(
                try_grab(*id),
                GrabStatus::ALREADY_GRABBED,
                "physical device {id} must be grabbed while blocked"
            );
        }
        // The synthetic path is NOT grabbed (SendInput compatibility).
        for id in &xtest {
            assert_eq!(
                try_grab(*id),
                GrabStatus::SUCCESS,
                "XTEST device {id} must stay free while blocked"
            );
            conn.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, *id)
                .unwrap()
                .check()
                .unwrap();
        }

        // Injection still lands while blocked: focused window must
        // receive the key press and the click.
        let win = conn.generate_id().unwrap();
        conn.create_window(
            0,
            win,
            root,
            100,
            100,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS)
                .override_redirect(1),
        )
        .unwrap();
        conn.map_window(win).unwrap();
        conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME)
            .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        host.set_cursor_pos(150, 150);
        std::thread::sleep(Duration::from_millis(50));
        host.send_key(0x41, KeyboardEventType::KeyPress);
        host.send_mouse_button(MouseEventCodes::Click, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut saw_key, mut saw_button) = (false, false);
        while Instant::now() < deadline && !(saw_key && saw_button) {
            match conn.poll_for_event().unwrap() {
                Some(Event::KeyPress(_)) => saw_key = true,
                Some(Event::ButtonPress(_)) => saw_button = true,
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(saw_key, "injected key must land while input is blocked");
        assert!(saw_button, "injected click must land while blocked");
        conn.destroy_window(win).unwrap();

        // Release restores the physical devices.
        assert!(host.block_input(false));
        assert!(host.block_input(false), "re-release is idempotent");
        for id in &physical {
            assert_eq!(
                try_grab(*id),
                GrabStatus::SUCCESS,
                "physical device {id} must be free after release"
            );
            conn.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, *id)
                .unwrap()
                .check()
                .unwrap();
        }

        // Dropping a blocking host releases too (no stuck grab).
        {
            let host2 = LinuxHost::new();
            assert!(host2.block_input(true));
        }
        for id in &physical {
            assert_eq!(
                try_grab(*id),
                GrabStatus::SUCCESS,
                "physical device {id} must be free after host drop"
            );
            conn.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, *id)
                .unwrap()
                .check()
                .unwrap();
        }
    }
}
