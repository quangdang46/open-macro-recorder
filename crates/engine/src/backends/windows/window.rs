//! Window management for the Windows backend — implementation of the
//! `EnumDesktopWindows`/`FindWindowByTitle`/`ShowWindow`/`SetWindowPos`/
//! `PostMessage` half of the specification plus `GetForegroundWindow*`
//! queries and the foreground-window "special" check (desktop / taskbar /
//! own process).

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::{BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Threading::AttachThreadInput;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, FindWindowW, GetDesktopWindow, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowPlacement, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, PostMessageW, SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync,
    SystemParametersInfoW, GWLP_HWNDPARENT, SPIF_SENDCHANGE, SPI_GETFOREGROUNDLOCKTIMEOUT,
    SPI_SETFOREGROUNDLOCKTIMEOUT, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WINDOWPLACEMENT,
};

use crate::backends::window_title::{window_title_from_utf16, MAX_WINDOW_TITLE_UTF16_UNITS};
use crate::backends::windows_pure::{
    build_matcher, show_cmd_to_window_state, window_exists_from_enumeration,
    window_list_enumeration_failure, window_op_enumeration_failure, window_op_failure_with_partial,
    window_op_partial_enumeration_failure, window_op_refused_failure, window_state_show_cmd,
    PartialEnumerationRearm, TitleMatcher, WindowOpFailure,
};
use crate::primitives::Rect;

/// `WM_CLOSE`.
const WM_CLOSE: u32 = 0x0010;
/// `Shell_TrayWnd` — the taskbar window class.
const TRAY_WND_CLASS: &str = "Shell_TrayWnd";

/// A window's title, bounded by the rule every backend shares
/// (`window_title::bound_window_title`). The read buffer holds
/// enough UTF-16 units for a full bounded title even when every
/// character is astral, plus the terminating NUL, so the shared
/// character bound — not a small fixed buffer — decides where a
/// long title ends, and a surrogate pair is never split by the
/// read. Empty when the window has no title or the query fails.
fn window_text(hwnd: HWND) -> String {
    let mut buf = vec![0u16; MAX_WINDOW_TITLE_UTF16_UNITS + 1];
    // SAFETY: plain Win32 query on a valid HWND; `buf` outlives
    // the call and its length is passed by the slice.
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    window_title_from_utf16(&buf[..len as usize])
}

/// `WNDENUMPROC` — identical signature to [`enum_windows_proc`].
type WndEnumProc = unsafe extern "system" fn(HWND, LPARAM) -> BOOL;

// `EnumDesktopWindows` (user32). The reference's P/Invoke
// calls it with `IntPtr.Zero` for `hDesktop`, which
// enumerates the desktop the calling thread is attached to (the input
// desktop under normal use) — on that desktop it yields the same
// top-level set as `EnumWindows`, but off-input-desktop edge cases
// differ, so the specified behaviour API is used verbatim.
//
// Declared locally rather than via the `windows` crate: the pinned
// 0.62 feature set does not enable `Win32_System_StationsAndDesktops`
// (where the crate exposes this function), and the signature's
// `HDESK` is just a nullable HANDLE — `isize` 0 matches
// `IntPtr.Zero`/`NULL`.
extern "system" {
    fn EnumDesktopWindows(hdesktop: isize, lpfn: WndEnumProc, lparam: LPARAM) -> BOOL;
}

/// The record strip's HWND — the specified `this.Handle` inside `RecordForm`.
/// `is_foreground_window_special` exempts ONLY this window (plus
/// desktop/taskbar/null), NOT every own-process window: with the main
/// window or a dialog focused, the specified behaviour records foreground-RELATIVE
/// coords. Registered by the UI once the strip's OS window exists.
static RECORD_STRIP_HWND: AtomicIsize = AtomicIsize::new(0);

/// Called by the UI layer (Windows only) with the record strip's native
/// handle. `0` means "not registered yet" — own-process windows then
/// count as non-special, matching C# once `RecordForm.Handle` exists.
pub fn set_record_strip_hwnd(hwnd: isize) {
    RECORD_STRIP_HWND.store(hwnd, Ordering::Relaxed);
}

/// Callback context threaded through `EnumDesktopWindows` via LPARAM.
struct EnumCtx<'a> {
    matcher: Option<TitleMatcher>,
    /// Step-limit warning sink for the matcher (GUI queue on
    /// playback); the callback evaluates the pattern per titled
    /// window, so the sink's dedup keeps it to one warning.
    warn: crate::dotnet_regex::RegexWarningSink<'a>,
    /// Collect mode: every visible non-empty title.
    titles: Vec<String>,
    /// `WinApi._foundHwd` — the LAST matching window wins:
    /// `EnumRegexWindowsProc` always returns true and keeps overwriting
    /// the field, so enumeration never stops early.
    found: HWND,
    /// Set when the callback hits the first non-empty titled window with
    /// an invalid regex — the specified `ArgumentException` propagates out of
    /// `EnumDesktopWindows`, so we stop the enumeration and panic AFTER it
    /// returns (a panic inside the `extern "system"` callback would
    /// abort the process across the FFI boundary instead of reaching the
    /// playback engine's `catch_unwind`).
    invalid_regex_hit: bool,
}

/// `EnumDesktopWindows` callback: `lParam` is `*mut EnumCtx`.
unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // A panic unwinding out of an `extern "system"` callback is UB/abort —
    // contain it and keep enumerating (BOOL(1) = continue), matching the
    // C# callback which never throws except the flagged invalid-regex case
    // (handled via `invalid_regex_hit`, not a panic).
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        enum_windows_proc_inner(hwnd, lparam)
    }))
    .unwrap_or(BOOL(1))
}

unsafe fn enum_windows_proc_inner(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the EnumCtx pointer passed to EnumDesktopWindows.
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    // SAFETY: plain Win32 queries on a valid HWND.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        // C# resolves the exclusion handles INSIDE every callback
        //: `FindWindow("Shell_TrayWnd")`,
        // `GetDesktopWindow()`, `FindWindow("Progman","Program Manager")`.
        // A missing taskbar yields a null handle — and C#'s
        // `owner == tray` then excludes every unowned top-level window;
        // `find_window_handle` returns the same null HWND, preserving
        // that quirk.
        let progman = find_window_handle("Progman", Some("Program Manager"));
        let desktop = GetDesktopWindow();
        let tray = find_window_handle(TRAY_WND_CLASS, None);
        // C# excludes the Progman window, the desktop window, and windows
        // whose owner is the taskbar (`GetWindowLong(hWnd, -8) == tray`).
        if hwnd == progman || hwnd == desktop {
            return BOOL(1);
        }
        if GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT) == tray.0 as isize {
            return BOOL(1);
        }
        let title = window_text(hwnd);
        if title.is_empty() {
            return BOOL(1);
        }
        if let Some(m) = &ctx.matcher {
            // `Regex.IsMatch` throws `ArgumentException` on the first
            // non-empty titled window; the exception unwinds through
            // `EnumDesktopWindows`. Flag it and stop — the panic is re-thrown
            // by the caller after `enum_windows` returns.
            if m.invalid_regex {
                ctx.invalid_regex_hit = true;
                return BOOL(0);
            }
            if m.is_match_warned(&title, ctx.warn) {
                // EnumRegexWindowsProc returns true unconditionally and
                // overwrites _foundHwd on every match — the last match
                // in EnumDesktopWindows order is the result.
                ctx.found = hwnd;
            }
        } else {
            ctx.titles.push(title);
        }
    }
    BOOL(1)
}

/// `FindWindow(className, windowText)` helper for the exclusion handles.
fn find_window_handle(class: &str, name: Option<&str>) -> HWND {
    let class = HSTRING::from(class);
    let name = name.map(HSTRING::from);
    // SAFETY: plain Win32 call; strings outlive the call.
    unsafe {
        FindWindowW(
            PCWSTR(class.as_ptr()),
            name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())),
        )
        .unwrap_or_default()
    }
}

/// Run `EnumDesktopWindows(NULL, ...)` with `ctx`, returning the raw
/// success flag — `NULL` `hDesktop` matches the specified `IntPtr.Zero`
///.
///
/// Callers split on the `Result`:
/// - `GetDesktopWindowsTitles` THROWS on enum failure — the
///   `WindowExists` caller keeps that throw when no collected
///   title matches (a command error, not false-forever), with the
///   searched caption in the message; a match collected before a
///   partway failure still counts, with a warn-once.
/// - `GetHWndByCaption` DISCARDS the return, so CLOSE/SWITCH/MOVE
///   WINDOW silently no-opped on enum failure, indistinguishable
///   from a not-found title, and silently acted on a match
///   collected before a partway failure. Those callers now
///   surface both as warn-once
///   [`WindowOpFailure::EnumerationFailed`] instead (the op still
///   no-ops with no match and still runs on a pre-failure match;
///   a not-found title stays silent).
/// - The window-picker list keeps the titles collected before the
///   failure and warns once, instead of a silently empty combo.
fn enum_windows(ctx: &mut EnumCtx<'_>) -> Result<(), u32> {
    let ptr = ctx as *mut EnumCtx;
    // SAFETY: ctx outlives the call; the callback only touches it.
    // `hDesktop = 0` (NULL) = the desktop the calling thread is attached
    // to — verbatim `IntPtr.Zero` from the specified P/Invoke.
    let ok = unsafe { EnumDesktopWindows(0, enum_windows_proc, LPARAM(ptr as isize)) };
    if !ok.as_bool() {
        // SAFETY: plain Win32 error query.
        let code = unsafe { GetLastError() }.0;
        return Err(code);
    }
    Ok(())
}

/// Titles of all visible top-level windows with a non-empty title —
/// `Host.GetWindowTitles`, plus the enumeration error code when
/// `EnumDesktopWindows` failed partway (the titles collected before
/// the failure are still returned).
pub fn window_titles_checked() -> (Vec<String>, Option<u32>) {
    let mut ctx = EnumCtx {
        matcher: None,
        warn: None,
        titles: Vec::new(),
        found: HWND::default(),
        invalid_regex_hit: false,
    };
    // Unlike `window_exists` (playback path: `GetDesktopWindowsTitles`
    // THROWS on enum failure, surfaced as a command error by the playback
    // engine's `catch_unwind`), this feeds the window-picker combos,
    // which the UI populates on its own thread — a panic here would escape
    // the engine entirely. An enum failure therefore degrades to the
    // partial list plus a warn-once GUI warning from the host; the user
    // can still type a title by hand.
    let failure = enum_windows(&mut ctx).err();
    (ctx.titles, failure)
}

/// Warn-once `(key, message)` for a failed picker-list enumeration
/// (see [`window_titles_checked`]).
pub fn window_titles_failure_warning(code: u32) -> (&'static str, String) {
    window_list_enumeration_failure(code)
}

/// `Host.GetForegroundWindowTitle` — "" becomes `None` for the trait's
/// `Option<String>` (the specified returned "" but callers treat empty as absent).
pub fn foreground_window_title() -> Option<String> {
    // SAFETY: plain Win32 call.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return None;
    }
    let title = window_text(hwnd);
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// `Host.IsForegroundWindowSpecial` — true when the foreground window is
/// the desktop, the taskbar (`Shell_TrayWnd`), null, or the RECORD STRIP
/// itself. `RecordForm` compares `foregroundWindow == this.Handle` —
/// only the strip's own handle, NOT any own-process window: a focused
/// main window or dialog yields foreground-RELATIVE coords like any
/// other app window.
/// (The bead mentions fullscreen detection via SHQueryUserNotificationState;
/// the specified never did that — this implementation keeps the specified checks exactly.
/// Fullscreen detection, if ever wanted, belongs in `screen_match`.)
pub fn is_foreground_window_special() -> bool {
    // SAFETY: plain Win32 calls.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return true;
        }
        if hwnd == windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow() {
            return true;
        }
        let tray_class = HSTRING::from(TRAY_WND_CLASS);
        // the specification — `WinApi.FindWindow("Shell_TrayWnd", "")`:
        // an EMPTY STRING title (a valid pointer to a NUL), not null.
        // (the specification/322 use `null` for the enum-exclusion lookups —
        // `find_window_handle` above already mirrors those.)
        const EMPTY_WSTR: &[u16] = &[0];
        let tray = FindWindowW(PCWSTR(tray_class.as_ptr()), PCWSTR(EMPTY_WSTR.as_ptr()));
        if let Ok(tray) = tray {
            if !tray.is_invalid() && hwnd == tray {
                return true;
            }
        }
        // `foregroundWindow == this.Handle` — the RecordForm strip
        // only. `0` (unregistered) matches nothing.
        hwnd.0 as isize == RECORD_STRIP_HWND.load(Ordering::Relaxed)
    }
}

/// `WinApi.WindowExists` — the IF WINDOW EXISTS / WAIT FOR WINDOW path.
/// Unlike `GetHWndByCaption` (used by Close/Switch/Move window), this
/// matches against `GetDesktopWindowsTitles` with `Trim()`-equality +
/// `Like`, and an invalid regex pattern returns `false` outright instead
/// of degrading to wildcard matching.
pub fn window_exists(
    title: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
) -> bool {
    // `WindowExists` calls `GetDesktopWindowsTitles()` FIRST — an
    // enum failure throws before the regex is ever compiled — and only
    // then builds the pattern inside try/catch -> false. The titles
    // collected before a partway failure are matched first here: a
    // collected match proves existence (warn-once naming the
    // caption, since a later match may have been missed), while
    // no match plus a failure keeps the throw — including on an
    // invalid pattern, which matches nothing and so still reaches
    // the enumeration panic rather than the clean-scan `false`.
    let mut ctx = EnumCtx {
        matcher: None,
        warn: None,
        titles: Vec::new(),
        found: HWND::default(),
        invalid_regex_hit: false,
    };
    let failure = enum_windows(&mut ctx).err();
    let regex = if treat_as_regex {
        crate::command::build_window_exists_regex(title)
    } else {
        None
    };
    // An invalid regex matches nothing; on a clean scan that is
    // the plain `false` below, on a failed scan the enumeration
    // throw. (`regex` is `None` for both non-regex and invalid.)
    let matched = !(treat_as_regex && regex.is_none())
        && ctx.titles.iter().any(|item| {
            crate::command::window_exists_item_match_warned(item, title, regex.as_ref(), warn)
        });
    // Panic AFTER the call returns (the callback already ran) so
    // it reaches the playback engine's `catch_unwind`, same
    // pattern as the invalid-regex panic in
    // `find_window_by_title_checked`. The message names the
    // searched caption — the bare Win32 code alone did not say
    // which lookup failed.
    window_exists_from_enumeration(matched, failure, title, warn, rearm)
}

/// `FindWindowByTitle` — `(match, failure)`: the last matching
/// window collected (if any) plus the `EnumDesktopWindows` error
/// code when enumeration failed. A match collected before a
/// partway failure is still used, as the discarded return used
/// `_foundHwd`, but the failure now travels with it so the caller
/// warns once instead of acting silently on a match that may not
/// be the last one; no match plus a failure is the caption never
/// being (fully) searched, distinct from a clean not-found
/// `(None, None)`. A stop landing during enumeration is
/// `(None, None)`: the aborted command performs no window op and
/// raises no warning.
pub fn find_window_by_title_checked(
    title: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> (Option<HWND>, Option<u32>) {
    let mut ctx = EnumCtx {
        matcher: Some(build_matcher(title, treat_as_regex)),
        warn,
        titles: Vec::new(),
        found: HWND::default(),
        invalid_regex_hit: false,
    };
    // `GetHWndByCaption` discards the `EnumDesktopWindows` return —
    // on enum failure with no match `_foundHwd` stays 0 and the
    // command silently no-ops, exactly like a not-found title,
    // and a match collected before a partway failure is acted on
    // silently. Keep the failure so the caller can warn once in
    // both cases; the op itself still no-ops / still runs.
    let enum_failure = enum_windows(&mut ctx).err();
    // `Regex.IsMatch` throws `ArgumentException` on the first
    // non-empty titled window — surface it here (outside the FFI
    // callback) so it reaches the playback engine's `catch_unwind`.
    // A pattern using .NET-only syntax (AC20) is valid C# and takes the
    // no-match path instead: `invalid_regex` stays false for it, the
    // matcher never hits, and this returns `None` (the Close/Switch/
    // Move command no-ops). The command layer queues the warn-once
    // GUI warning for it — this used to log to stderr on every call.
    if ctx.invalid_regex_hit && !is_stopped() {
        panic!("parsing \"{title}\": Invalid pattern");
    }
    if is_stopped() {
        // Stop landed during enumeration: no match, so the
        // caller performs no window op after the abort (and an
        // invalid pattern stays silent instead of popping the
        // error dialog for the aborted command). An enumeration
        // failure racing the stop stays silent too.
        return (None, None);
    }
    let found = if ctx.found.is_invalid() {
        None
    } else {
        Some(ctx.found)
    };
    (found, enum_failure)
}

/// `CloseWindowByTitle` — `PostMessage(WM_CLOSE)`. Returns the
/// failure when the window was found but the post was refused
/// (UIPI: an elevated target rejects messages from a non-elevated
/// macro), when the desktop windows could not be enumerated so
/// the caption was never searched, or when enumeration failed
/// partway after a match was collected (the close still runs on
/// that match) — so the caller can warn once instead of playback
/// silently continuing. A not-found title is `None` — a silent
/// no-op on every backend.
pub fn close_window_by_title(
    title: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<WindowOpFailure> {
    let (found, failure) = find_window_by_title_checked(title, treat_as_regex, warn, is_stopped);
    let hwnd = match found {
        Some(hwnd) => hwnd,
        None => {
            return failure.map(|code| window_op_enumeration_failure("close window", title, code))
        }
    };
    if is_stopped() {
        return None;
    }
    let partial =
        failure.map(|code| window_op_partial_enumeration_failure("close window", title, code));
    // SAFETY: posting to a valid top-level window handle.
    match unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) } {
        Ok(()) => partial,
        Err(e) => Some(window_op_failure_with_partial(
            window_op_refused_failure("close window", title, &e.to_string()),
            partial,
        )),
    }
}

/// `SwitchToWndByCaption` — `WinApi.SwitchToWindow`. Returns the
/// failure when the window was found but never became the
/// foreground window (foreground lock, elevated target), when
/// enumeration failed so the caption was never searched, or when
/// enumeration failed partway after a match was collected (the
/// switch still runs on that match) — so the following
/// keystrokes are not silently typed into the wrong window. A
/// not-found title is `None`, like CLOSE.
pub fn switch_to_window_by_title(
    title: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<WindowOpFailure> {
    let (found, failure) = find_window_by_title_checked(title, treat_as_regex, warn, is_stopped);
    let hwnd = match found {
        Some(hwnd) => hwnd,
        None => {
            return failure
                .map(|code| window_op_enumeration_failure("switch to window", title, code))
        }
    };
    if is_stopped() {
        return None;
    }
    let partial =
        failure.map(|code| window_op_partial_enumeration_failure("switch to window", title, code));
    if switch_to_window(hwnd) {
        partial
    } else {
        Some(window_op_failure_with_partial(
            window_op_refused_failure(
                "switch to window",
                title,
                "the window did not become the foreground window",
            ),
            partial,
        ))
    }
}

/// `WinApi.SwitchToWindow` verbatim:
/// 1. `ShowWindow(SW_RESTORE)` ONLY when `IsIconic` (maximized windows
///    are left alone).
/// 2. `SetForegroundWindow` → `ShowWindowAsync(SW_SHOW)` →
///    `SetForegroundWindow`.
/// 3. `AttachThreadInput` our thread to the foreground window's thread,
///    `BringWindowToTop` + `SetForegroundWindow`, detach.
/// 4. If the foreground window still isn't the target, retry the
///    BringWindowToTop/SetForegroundWindow pair inside the
///    foreground-lock-timeout SPI_GET/SPI_SET calls the specified issued
///    (with NULL pvParam, implemented verbatim — the GET is a no-op and the
///    SETs write timeout 0 / "restore" 0, exactly as the specified behaviour).
/// Returns whether the target actually ended up foreground — the
/// individual `SetForegroundWindow` results are not decisive (the
/// specified sequence retries through several mechanisms), the
/// final foreground window is.
fn switch_to_window(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is a live top-level window from EnumDesktopWindows; all
    // calls below are plain Win32 window-manager operations on it.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        let _ = ShowWindowAsync(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);

        let prev_fg = GetForegroundWindow();
        // C# passed IntPtr.Zero for lpdwProcessId — we only need the
        // thread ids for AttachThreadInput.
        let fg_thread = GetWindowThreadProcessId(prev_fg, None);
        let target_thread = GetWindowThreadProcessId(hwnd, None);
        if AttachThreadInput(target_thread, fg_thread, true).as_bool() {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(target_thread, fg_thread, false);
        }
        // C#: `if (GetForegroundWindow() != hwnd)` — compares against the
        // TARGET window, not the previously captured foreground window.
        if GetForegroundWindow() != hwnd {
            let _ = SystemParametersInfoW(
                SPI_GETFOREGROUNDLOCKTIMEOUT,
                0,
                None,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
            let _ = SystemParametersInfoW(SPI_SETFOREGROUNDLOCKTIMEOUT, 0, None, SPIF_SENDCHANGE);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SystemParametersInfoW(SPI_SETFOREGROUNDLOCKTIMEOUT, 0, None, SPIF_SENDCHANGE);
        }
        GetForegroundWindow() == hwnd
    }
}

/// `SetWindowRectByTitle` — specified state codes: 2=Maximized, 1=Minimized,
/// anything else = normal. `rect` applies only to the normal state (the
/// `rect.HasValue` check happens after ShowWindow regardless of state —
/// preserved: rect is applied whenever provided).
///
/// `MoveWindowCommand` (State==Normal) runs TWO separate
/// `GetHWndByCaption`/`EnumDesktopWindows` passes in C#:
/// `SetWindowStateWindowByCaption` then `ResizeWindowByCaption`. The
/// `ShowWindow` between them can change z-order/visibility, so the
/// resize leg re-enumerates and may last-match a DIFFERENT same-titled
/// window — reproduced here: `rect.is_some()` is exactly the State==0
/// gate (the command layer only passes `Some` for state 0).
/// Returns the failure when the rect leg's `SetWindowPos` was
/// refused (UIPI/elevated target), when either enumeration pass
/// failed so a leg never searched for the caption, or when a pass
/// failed partway after a match was collected (that leg still ran
/// on the match), for the caller's one-time warning. The state
/// leg's `ShowWindow` returns the PREVIOUS visibility, not
/// success, so it has no failure to report; a not-found title is
/// `None`, like CLOSE/SWITCH.
pub fn set_window_rect_by_title(
    title: &str,
    treat_as_regex: bool,
    state: i32,
    rect: Option<Rect>,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<WindowOpFailure> {
    // Pass 1 (`SetWindowStateWindowByCaption`): a not-found here only
    // skips the `ShowWindow` — C# still falls through to
    // `ResizeWindowByCaption`, whose own `GetHWndByCaption` is pass 2
    // below (w8-window-ops F1: it runs unconditionally, so a window
    // appearing in the µs-gap between the two enums still gets
    // `SetWindowPos` with no state change). Enumeration failures
    // are remembered: a partway failure after a match (either
    // pass) and a pass-1 failure with no match (the state leg
    // never searched) are both reported if no refusal supersedes
    // them.
    let mut enum_failure: Option<u32> = None;
    let mut partial_failure: Option<WindowOpFailure> = None;
    let (pass1_found, pass1_failure) =
        find_window_by_title_checked(title, treat_as_regex, warn, is_stopped);
    match (pass1_found, pass1_failure) {
        (Some(_), Some(code)) => {
            partial_failure = Some(window_op_partial_enumeration_failure(
                "move window",
                title,
                code,
            ));
        }
        (None, Some(code)) => enum_failure = Some(code),
        _ => {}
    }
    if let Some(hwnd) = pass1_found {
        if is_stopped() {
            return None;
        }
        // SAFETY: valid window handle.
        unsafe {
            // State codes 2=Maximized / 1=Minimized / else Normal — the
            // mapping lives in windows_pure (unit-tested off-Windows).
            let sw = windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD(
                window_state_show_cmd(state),
            );
            let _ = ShowWindow(hwnd, sw);
        }
    }
    if let Some(r) = rect {
        if is_stopped() {
            return None;
        }
        // Second `EnumDesktopWindows` pass — see the doc comment.
        let (pass2_found, pass2_failure) =
            find_window_by_title_checked(title, treat_as_regex, warn, is_stopped);
        let hwnd = match (pass2_found, pass2_failure) {
            (Some(hwnd), failure) => {
                if let Some(code) = failure {
                    // The resize leg still runs on this match; warn
                    // once that a later match may have been missed
                    // (unless pass 1 already reported the same).
                    if partial_failure.is_none() {
                        partial_failure = Some(window_op_partial_enumeration_failure(
                            "move window",
                            title,
                            code,
                        ));
                    }
                }
                hwnd
            }
            // Not found on the resize leg: a pass-1 partway failure
            // (state leg acted on a pre-failure match) or full
            // failure (state leg never searched) still reports,
            // as does this pass failing with no match.
            (None, failure) => {
                return partial_failure.or_else(|| {
                    failure
                        .or(enum_failure)
                        .map(|code| window_op_enumeration_failure("move window", title, code))
                })
            }
        };
        if is_stopped() {
            return None;
        }
        // SAFETY: valid window handle.
        if let Err(e) = unsafe {
            SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.width(),
                r.height(),
                SWP_SHOWWINDOW,
            )
        } {
            return Some(window_op_failure_with_partial(
                window_op_refused_failure("move window", title, &e.to_string()),
                partial_failure,
            ));
        }
    }
    // No refusal: a partway failure on either pass (a leg acted
    // on a pre-failure match) or a pass-1 full failure (state leg
    // skipped, resize leg absent or landed) is still reported,
    // stop-gated by the caller like every window-op failure.
    if is_stopped() {
        return None;
    }
    partial_failure.or_else(|| {
        enum_failure.map(|code| window_op_enumeration_failure("move window", title, code))
    })
}

/// `WinApi.GetHWndByCaption` + `GetWindowState` + `GetWndPosition` —
/// `EditMoveWndForm.btnGetWndPos`. The button hardcodes
/// `treatAsRegex: false`, so the non-regex matcher applies.
/// `GetWindowState` reads `GetWindowPlacement.showCmd` and maps
/// 3->Maximized(2), 2->Minimized(1), else Normal(0) — verbatim, NOT
/// `IsIconic`/`IsZoomed` (which can disagree with the stored
/// `showCmd`, e.g. a window minimized while another app held
/// foreground).
/// `GetWndPosition` is `GetWindowRect` as (left, top, right, bottom)
/// edges. `(info, failure)`: `info` is `None` when no window
/// matches; `failure` carries the enumeration error code when
/// the desktop windows could not be enumerated — with no match
/// the caption was never searched (the host warns once instead
/// of the form silently zeroing its fields like a not-found
/// caption), and with a match collected before the partway
/// failure the fields still fill from that match but the host
/// warns once that a later matching window may have been missed.
pub fn window_info_by_title(caption: &str) -> (Option<(i32, Rect)>, Option<u32>) {
    let (found, failure) = find_window_by_title_checked(caption, false, None, &|| false);
    let hwnd = match found {
        Some(hwnd) => hwnd,
        None => return (None, failure),
    };
    // SAFETY: `hwnd` is a live top-level window from EnumDesktopWindows; all
    // three queries are plain Win32 reads.
    unsafe {
        // the specification GetWindowState: `lpwndpl.length =
        // Marshal.SizeOf(lpwndpl)` then `GetWindowPlacement`; a failed
        // call leaves showCmd 0 → Normal, like the specified's zeroed struct.
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        let _ = GetWindowPlacement(hwnd, &mut wp);
        // showCmd 3->Maximized(2), 2->Minimized(1), else Normal(0) —
        // verbatim, NOT IsIconic/IsZoomed (windows_pure, unit-tested).
        let state = show_cmd_to_window_state(wp.showCmd);
        let mut rc = RECT::default();
        // `GetWndPosition` returns `Rectangle.Empty` on failure —
        // the form then zeroes the numeric fields (not "leave them").
        let rect = if GetWindowRect(hwnd, &mut rc).is_ok() {
            Rect::new(rc.left, rc.top, rc.right, rc.bottom)
        } else {
            Rect::EMPTY
        };
        (Some((state, rect)), failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ENG-9: `window_titles_checked` feeds the window-picker combos,
    /// which the UI populates on its own thread — an
    /// `EnumDesktopWindows` failure must degrade to the partial list
    /// plus an error code for the host's warn-once warning, never
    /// panic out of the engine (contrast `window_exists`, whose
    /// playback path keeps the specified `GetDesktopWindowsTitles`
    /// throw so the playback `catch_unwind` reports it as a command
    /// error). Runs on Windows only; on a healthy desktop this just
    /// returns the live titles with no failure code.
    #[test]
    fn window_titles_never_panics() {
        let (titles, failure) = window_titles_checked();
        assert!(titles.iter().all(|t| !t.is_empty()));
        if failure.is_none() {
            assert!(window_titles_failure_warning(5).1.contains("code 5"));
        }
    }
}
