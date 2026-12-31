//! Windows backend for `PlatformHost` (+ `InputRecorder` via [`WinInputRecorder`]).
//!
//! Port of the specification / the specification:
//! - input injection: `SendInput` `INPUT` structs (`input.rs`)
//! - global hotkeys: `RegisterHotKey` on a dedicated message-pump thread
//! - recording hooks: WH_KEYBOARD_LL + WH_MOUSE_LL -> [`Recorder`]
//!   (`recorder.rs`, `input::InputHook`)
//! - clipboard: CF_UNICODETEXT + all-formats HGLOBAL snapshot (`clipboard.rs`)
//! - screen: GDI BitBlt -> RGB24 (`screen.rs`, written by the screen bead)
//! - windows/processes: EnumWindows/Toolhelp32 (`window.rs`, `process.rs`)

mod clipboard;
mod input;
pub(crate) mod process;
mod recorder;
mod screen;
pub mod window;

pub use input::{watch_any_input, HotkeyManager, InputHook, RecordedInput};
pub use recorder::WinInputRecorder;

use std::ffi::c_void;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Mutex};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::Shutdown::{
    ExitWindowsEx, LockWorkStation, EXIT_WINDOWS_FLAGS, SHUTDOWN_REASON,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::BlockInput;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetSystemMetrics, LoadCursorW, CURSORINFO, SM_SWAPBUTTON, SW_SHOWNORMAL,
};

use crate::backends::windows_pure as pure;
use crate::host::{
    bounded_warning_line, warning_line, InputWatch, PlatformHost, ScreenCapture,
    ScreenCaptureRgb24, WarningClaim, WarningGate,
};
use crate::primitives::{HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect};

/// The real Windows backend. Stateless apart from the hotkey manager and
/// the last-injected-input timestamp (read by the pause-on-mouse poller).
pub struct WindowsHost {
    hotkeys: HotkeyManager,
    last_injected_ms: AtomicI64,
    keep_awake: Mutex<KeepAwakeState>,
    /// Degradation warnings queued for the GUI
    /// (`take_backend_warnings`), deduplicated by kind+subject
    /// and dialog-capped — stderr alone is invisible in the
    /// GUI app.
    backend_warnings: Mutex<Vec<String>>,
    warning_gate: Mutex<WarningGate>,
}

/// Refcounted keep-awake request. `SetThreadExecutionState` state is
/// PER-THREAD and playback acquires/releases from different threads
/// (start on the UI thread, finish on the worker), so a dedicated
/// thread owns the state: it sets
/// `ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED`
/// (no idle sleep, no display blank/screensaver), parks until the
/// release signal, then clears back to plain `ES_CONTINUOUS` on the
/// same thread and exits. Thread exit alone would also drop the
/// state; the explicit clear keeps the pairing obvious.
#[derive(Default)]
struct KeepAwakeState {
    count: u32,
    release: Option<mpsc::Sender<()>>,
}

impl KeepAwakeState {
    /// Acquire on the 0→1 transition (retrying on a later acquire if
    /// an earlier attempt failed). Returns `true` when the execution
    /// state is actually held. Both failure modes used to be
    /// discarded — a refused thread spawn and a
    /// `SetThreadExecutionState` returning 0 — so a long macro could
    /// sleep/lock mid-run while the user believed it was inhibited;
    /// the caller warns once instead, like the Linux arm.
    fn acquire(&mut self) -> bool {
        self.count += 1;
        if self.release.is_some() {
            return true;
        }
        let (tx, rx) = mpsc::channel::<()>();
        let (result_tx, result_rx) = mpsc::channel::<bool>();
        let spawned = std::thread::Builder::new()
            .name("openrecorder-keep-awake".into())
            .spawn(move || {
                // SAFETY: plain Win32 call on this dedicated thread.
                let previous = unsafe {
                    SetThreadExecutionState(
                        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
                    )
                };
                let ok = pure::execution_state_set_ok(previous.0);
                // Report synchronously so `acquire` can warn on
                // failure instead of assuming the state is held.
                let _ = result_tx.send(ok);
                if !ok {
                    return;
                }
                let _ = rx.recv();
                // SAFETY: same thread that set the state. The clear
                // result is not reported: thread exit drops the
                // per-thread state anyway.
                unsafe {
                    SetThreadExecutionState(ES_CONTINUOUS);
                }
            });
        if spawned.is_err() {
            return false;
        }
        match result_rx.recv() {
            Ok(true) => {
                self.release = Some(tx);
                true
            }
            // The call failed (or the thread died before reporting):
            // nothing is held, and `release` stays `None` so a later
            // acquire retries instead of counting a phantom hold.
            _ => false,
        }
    }

    fn release(&mut self) {
        if self.count == 0 {
            return;
        }
        self.count -= 1;
        if self.count == 0 {
            if let Some(tx) = self.release.take() {
                let _ = tx.send(());
            }
        }
    }
}

impl WindowsHost {
    pub fn new() -> Self {
        // Declare per-monitor DPI awareness once so capture, cursor and
        // input injection share physical-pixel coordinates. The C# app
        // got awareness from its manifest — `dpiAware`/`PerMonitor` v1,
        // NOT v2: v2 changes `GetWindowRect`-family metrics on mixed-DPI
        // systems, so stay on the manifest's actual level.
        static DPI_ONCE: std::sync::Once = std::sync::Once::new();
        DPI_ONCE.call_once(|| {
            // SAFETY: plain Win32 call; failure is ignored like the specified
            // manifest path which simply wouldn't apply.
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
            }
        });
        Self {
            hotkeys: HotkeyManager::new(),
            last_injected_ms: AtomicI64::new(0),
            keep_awake: Mutex::new(KeepAwakeState::default()),
            backend_warnings: Mutex::new(Vec::new()),
            warning_gate: Mutex::new(WarningGate::default()),
        }
    }

    /// Extra surface (not in `PlatformHost`): type `text` as UTF-16
    /// `KEYEVENTF_UNICODE` key events. The C# specified always pasted via
    /// clipboard; exposed for future direct-text needs.
    pub fn send_text(&self, text: &str) {
        // Stamp BEFORE SendInput: a pause-on-mouse poll observing the
        // injected move in the gap between SendInput returning and the
        // stamp landing would count it as user input.
        self.touch_injected();
        input::send_text(text);
    }

    /// `Host.LastInjectedInputMs = Environment.TickCount` — stamped before
    /// every input event WE inject (see `send_text` for why the order
    /// matters).
    fn touch_injected(&self) {
        self.last_injected_ms.store(tick_count(), Ordering::Relaxed);
    }

    fn claim_warning(&self, key: &str, msg: &str) -> WarningClaim {
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .claim(key, msg)
    }

    fn push_backend_warning(&self, msg: String) {
        self.backend_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(msg);
    }

    /// Log every failure, queue the GUI warning once per
    /// kind+subject within the dialog caps (OPEN FILE).
    fn log_and_queue_warning(&self, key: &str, msg: String) {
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

    /// A clean window enumeration ends the failure episode on
    /// every surface (picker, lookup, ops, MOVE-dialog probe):
    /// re-arm the whole family, not just this surface's key, or
    /// a later failure on another surface stays silent. Also
    /// re-arms the headless/Test stderr dedup for the partial
    /// warning.
    fn rearm_window_enumeration_warnings(&self) {
        pure::rearm_partial_enumeration_warning(
            pure::WINDOW_PARTIAL_ENUMERATION_KEY,
            Some(&|_| {
                for key in pure::WINDOW_ENUMERATION_WARNING_KEYS {
                    self.forget_backend_warning_key(key);
                }
            }),
        );
    }

    /// [`Self::rearm_window_enumeration_warnings`] for the
    /// process enumeration (picker list + playback partial).
    fn rearm_process_enumeration_warnings(&self) {
        pure::rearm_partial_enumeration_warning(
            pure::PROCESS_PARTIAL_ENUMERATION_KEY,
            Some(&|_| {
                for key in pure::PROCESS_ENUMERATION_WARNING_KEYS {
                    self.forget_backend_warning_key(key);
                }
            }),
        );
    }

    /// CLOSE/SWITCH/MOVE WINDOW failure surface: the window was
    /// found but the OS refused the operation (an elevated target
    /// rejecting a non-elevated macro, the foreground lock), the
    /// desktop windows could not be enumerated so the caption was
    /// never searched, or enumeration failed partway after a
    /// match was collected and acted on. The results used to be
    /// discarded entirely, so playback carried on against a
    /// window that never closed/switched/moved — an enumeration
    /// failure indistinguishable from a not-found title — or
    /// silently acted on a match that may not have been the last
    /// one. Queue a one-time backend warning (GUI + stderr):
    /// refusals share one key across the three ops so one
    /// elevation mismatch warns once (the macOS arm's
    /// `macos-window-ops` pattern), enumeration failures warn
    /// under their own key without the elevation hint, and a
    /// clean op re-arms both. A merely not-found title stays a
    /// silent no-op, like every backend.
    fn warn_window_op_failure(
        &self,
        failure: Option<pure::WindowOpFailure>,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if failure.is_none() {
            // The op landed (or the title was genuinely not found
            // after a successful enumeration): a later failure
            // warns again instead of staying latched for the
            // host's lifetime.
            self.forget_backend_warning_key("windows-window-ops");
            self.rearm_window_enumeration_warnings();
        }
        // A failure racing a stop stays silent: no warning dialog
        // for the aborted command, and the dedup slot survives
        // for the next unstopped failure.
        if let Some(failure) = failure.filter(|_| !is_stopped()) {
            if failure.is_enumeration_failure() {
                self.queue_backend_warning(
                    "windows-window-enumeration-unavailable",
                    failure.message().to_string(),
                );
            } else {
                self.queue_backend_warning(
                    "windows-window-ops",
                    format!(
                        "{} — the target window may be running elevated; \
                         run this app elevated too, or close/switch/move it manually",
                        failure.message()
                    ),
                );
            }
        }
    }
}

impl Default for WindowsHost {
    fn default() -> Self {
        Self::new()
    }
}

/// `Environment.TickCount64` / `GetTickCount64` — milliseconds since boot.
fn tick_count() -> i64 {
    // SAFETY: pure query.
    (unsafe { GetTickCount64() }) as i64
}

/// `Marshal.GetHINSTANCE(Assembly.GetExecutingAssembly().GetModules()[0])`
/// — the main module's HMODULE via `GetModuleHandleW(NULL)`. Used as the
/// `hMod` argument to `SetWindowsHookExW`.
fn exe_module_handle() -> isize {
    // SAFETY: NULL module name = the process's own executable module.
    unsafe { GetModuleHandleW(PCWSTR::null()) }
}

/// `timeBeginPeriod`/`timeEndPeriod` via winmm.
fn time_begin_period(ms: u32) {
    // SAFETY: plain winmm call.
    unsafe {
        windows::Win32::Media::timeBeginPeriod(ms);
    }
}

fn time_end_period(ms: u32) {
    // SAFETY: plain winmm call.
    unsafe {
        windows::Win32::Media::timeEndPeriod(ms);
    }
}

// ---- raw kernel32 FFI -------------------------------------------------
//
// `Win32::Globalization`/`Win32::System::LibraryLoader` features are not
// enabled in Cargo.toml, so the ANSI conversion and the lazy rasdlg.dll
// resolution below go through plain extern declarations (kernel32 is
// always linked; rasdlg.dll is resolved at runtime like the specified
// P/Invoke, which also loads it lazily).

#[link(name = "kernel32")]
extern "system" {
    /// `WideCharToMultiByte` — CP_ACP conversion for CF_TEXT clipboard
    /// data. (The VPN entry name goes through `RasDialDlgW` as UTF-16 —
    /// see `ras_dial_connection`.)
    fn WideCharToMultiByte(
        codepage: u32,
        flags: u32,
        lpwidecharstr: *const u16,
        cchwidechar: i32,
        lpmultibytestr: *mut u8,
        cbmultibyte: i32,
        lpdefaultchar: *const u8,
        lpuseddefaultchar: *mut i32,
    ) -> i32;
    fn LoadLibraryW(lpfilename: PCWSTR) -> isize;
    /// `GetModuleHandleW` — NULL name returns the executable's own
    /// HMODULE (the `Marshal.GetHINSTANCE(main module)` equivalent used
    /// as `hMod` for `SetWindowsHookExW` in the specification).
    fn GetModuleHandleW(lpmodulename: PCWSTR) -> isize;
    /// `GetProcAddress` takes an ANSI (LPSTR) procedure name.
    fn GetProcAddress(hmodule: isize, lpprocname: *const u8) -> *mut c_void;
    fn FreeLibrary(hmodule: isize) -> i32;
}

/// `CP_ACP` — the system ANSI codepage .NET used for `CharSet.Ansi`/
/// `CharSet.Auto` string marshaling and for CF_TEXT clipboard data.
const CP_ACP: u32 = 0;
/// `CP_OEMCP` — the system OEM codepage used for CF_OEMTEXT clipboard
/// data (what the OLE clipboard synthesizes for `SetDataObject(string)`).
const CP_OEMCP: u32 = 1;

/// NUL-terminated single-byte-codepage bytes of `text`, via two-call
/// `WideCharToMultiByte` (size query, then convert). `None` on API
/// failure — callers treat that as "no rendering in that codepage",
/// matching the specified paths that simply had no fallback. Used for CF_TEXT
/// (CP_ACP via [`ansi_c_string`]) and CF_OEMTEXT (CP_OEMCP via
/// [`oem_c_string`]) clipboard data; the VPN path no longer uses ANSI
/// conversion (RasDialDlgW takes UTF-16 directly).
fn codepage_c_string(text: &str, codepage: u32) -> Option<Vec<u8>> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0); // NUL terminator; cchWideChar = -1 expects it
                  // SAFETY: kernel32 export; NULL output buffer = size query only.
    let needed = unsafe {
        WideCharToMultiByte(
            codepage,
            0,
            wide.as_ptr(),
            -1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: buf is `needed` bytes, exactly what the query returned.
    let written = unsafe {
        WideCharToMultiByte(
            codepage,
            0,
            wide.as_ptr(),
            -1,
            buf.as_mut_ptr(),
            buf.len() as i32,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if written <= 0 {
        return None;
    }
    buf.truncate(written as usize);
    Some(buf)
}

/// NUL-terminated CP_ACP bytes of `text` — the CF_TEXT rendering.
fn ansi_c_string(text: &str) -> Option<Vec<u8>> {
    codepage_c_string(text, CP_ACP)
}

/// NUL-terminated CP_OEMCP bytes of `text` — the CF_OEMTEXT rendering
/// the OLE clipboard publishes alongside CF_TEXT for a string.
fn oem_c_string(text: &str) -> Option<Vec<u8>> {
    codepage_c_string(text, CP_OEMCP)
}

/// `Host.IsWaitCursor` — `GetCursorInfo().hCursor == LoadCursor(IDC_WAIT)`.
fn is_wait_cursor() -> bool {
    // SAFETY: plain Win32 calls.
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return false;
        }
        // IDC_WAIT = MAKEINTRESOURCE(32514) — value pinned in windows_pure.
        let wait = LoadCursorW(None, PCWSTR(pure::IDC_WAIT_RESOURCE as *const u16));
        match wait {
            Ok(wait) => ci.hCursor == wait,
            Err(_) => false,
        }
    }
}

/// `ShellExecuteW` wrapper. `verb = None` passes `lpVerb = NULL` —
/// the DEFAULT verb, matching .NET `Process.Start` with an unset
/// `ProcessStartInfo.Verb` (the CLR passes NULL to `ShellExecuteEx`,
/// NOT the literal `"open"`). `Some("runas")` is the only explicit verb
/// the specified behaviour ever sets (`FileOpenCommand` admin path).
/// Returns the `HINSTANCE`/error code (`<= 32` is `SE_ERR_*`).
///
/// The launched program/document is intentionally detached and is
/// NOT assigned to the kill-on-close Job Object that guards the
/// `dotnet` child (see `csharp_runner::assign_to_kill_on_close_job`):
/// `OPEN FILE` / `OPEN WEBSITE` hand the target to the user to keep
/// using after playback — and after the recorder exits — exactly
/// like the specified `Process.Start`. A job here would kill the
/// user's app (unsaved work included) on normal exit; this API also
/// returns no process handle that could be assigned.
fn shell_execute(verb: Option<&str>, file: &str, params: Option<&str>, dir: Option<&str>) -> isize {
    let verb = verb.map(HSTRING::from);
    let file = HSTRING::from(file);
    let params = params.map(HSTRING::from);
    let dir = dir.map(HSTRING::from);
    let verb_pc = verb
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    let params_pc = params
        .as_ref()
        .map(|p| PCWSTR(p.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    let dir_pc = dir
        .as_ref()
        .map(|d| PCWSTR(d.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    // SAFETY: all strings outlive the call; hwnd NULL.
    unsafe {
        ShellExecuteW(
            None,
            verb_pc,
            PCWSTR(file.as_ptr()),
            params_pc,
            dir_pc,
            SW_SHOWNORMAL,
        )
        .0 as isize
    }
}

impl PlatformHost for WindowsHost {
    // ---- cursor / mouse ----

    fn set_cursor_pos(&self, x: i32, y: i32) {
        // Stamp before SendInput — see `send_text`.
        self.touch_injected();
        input::set_cursor_pos(x, y);
    }
    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        input::cursor_pos()
    }
    fn send_mouse_button(&self, code: MouseEventCodes, delta: i32) {
        let _ = self.send_mouse_button_checked(code, delta);
    }
    fn send_mouse_button_checked(&self, code: MouseEventCodes, delta: i32) -> bool {
        // Stamp before SendInput — see `send_text`.
        self.touch_injected();
        input::send_mouse_button_checked(code, delta)
    }
    /// `GetSystemMetrics(SM_SWAPBUTTON) != 0`.
    fn mouse_buttons_swapped(&self) -> bool {
        // SAFETY: pure query.
        (unsafe { GetSystemMetrics(SM_SWAPBUTTON) }) != 0
    }

    // ---- keyboard ----

    fn send_key(&self, vk: i32, event: KeyboardEventType) {
        let _ = self.send_key_checked(vk, event);
    }
    fn send_key_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
        // Stamp before SendInput — see `send_text`.
        self.touch_injected();
        input::send_key_checked(vk, event)
    }
    /// `keybd_event` semantics for `MacroCommand.SendControlV`: forced
    /// EXTENDEDKEY on both Ctrl and 'V', `wScan = 0`.
    fn send_keybd_event(&self, vk: i32, event: KeyboardEventType) {
        let _ = self.send_keybd_event_checked(vk, event);
    }
    fn send_keybd_event_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
        self.touch_injected();
        input::send_keybd_event_checked(vk, event)
    }
    fn try_register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        self.hotkeys.try_register(vk, mods, on_press)
    }
    fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
        self.hotkeys.unregister(vk, mods);
    }
    fn unregister_hotkeys(&self) {
        self.hotkeys.unregister_all();
    }
    fn watch_any_input(&self, on_input: Box<dyn FnMut() + Send>) -> Option<Box<dyn InputWatch>> {
        input::watch_any_input(on_input)
    }

    fn watch_mouse_moves(
        &self,
        on_move: Box<dyn FnMut(i64) + Send>,
    ) -> Option<Box<dyn InputWatch>> {
        input::watch_mouse_moves(on_move)
    }

    // ---- clipboard ----

    fn clipboard_get_text(&self) -> Option<String> {
        clipboard::clipboard_get_text()
    }
    fn clipboard_get_text_capped(&self, max_bytes: usize) -> crate::host::ClipboardTextRead {
        clipboard::clipboard_get_text_capped(max_bytes)
    }
    fn clipboard_set_text(&self, text: &str) {
        clipboard::clipboard_set_text(text);
    }
    /// `ClipboardHelper.SetClipboardValue`'s `GetOpenClipboardWindow`
    /// gate — `false` = stayed contended
    /// past ~1 s, a terminal give-up with no write and no retry.
    fn clipboard_wait_for_free(&self) -> bool {
        clipboard::wait_for_clipboard_free()
    }
    /// ONE `Clipboard.SetDataObject` attempt — `false` only when the
    /// write could not be issued (clipboard would not open / empty
    /// failed); the engine owns the 20×150 ms retry.
    fn clipboard_try_set_text(&self, text: &str) -> bool {
        clipboard::clipboard_try_set_text(text)
    }
    fn clipboard_clear(&self) {
        clipboard::clipboard_clear();
    }
    /// `false` when the clipboard would not open or the empty
    /// failed — CLEAR CLIPBOARD warns instead of failing silently.
    fn clipboard_try_clear(&self) -> bool {
        clipboard::clipboard_try_clear()
    }
    fn clipboard_snapshot_formats(&self) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new(clipboard::clipboard_snapshot_formats()))
    }
    /// Bounded by total HGLOBAL payload, checked from each
    /// format's size before copying it — the TYPE TEXT dance
    /// never duplicates an oversize clipboard.
    fn clipboard_snapshot_formats_capped(
        &self,
        max_bytes: usize,
    ) -> crate::host::ClipboardFormatsSnapshot {
        clipboard::clipboard_snapshot_formats_capped(max_bytes)
    }
    fn clipboard_restore_formats(&self, snapshot: Box<dyn std::any::Any + Send>) {
        let _ = self.clipboard_try_restore_formats(snapshot);
    }
    /// `false` when the clipboard would not open or the empty
    /// failed — the TYPE TEXT dance warns that the previous
    /// contents may be lost instead of failing silently.
    fn clipboard_try_restore_text(&self, text: &str) -> bool {
        clipboard::clipboard_try_restore_text(text)
    }
    fn clipboard_try_restore_formats(&self, snapshot: Box<dyn std::any::Any + Send>) -> bool {
        match snapshot.downcast::<clipboard::ClipboardSnapshot>() {
            Ok(list) => clipboard::clipboard_restore_formats(*list),
            // Foreign snapshot payload — the specified `is not List<ClipFormat>`
            // guard equivalent: nothing was restored.
            Err(_) => false,
        }
    }
    /// `GetClipboardSequenceNumber` — see
    /// `clipboard::clipboard_change_counter`.
    fn clipboard_change_counter(&self) -> Option<u64> {
        clipboard::clipboard_change_counter()
    }

    // ---- screen ----

    /// Primary-monitor width (`SM_CXSCREEN`) — behaviour compatibility; see `screen.rs`.
    fn screen_coords_physical(&self) -> bool {
        true
    }
    fn screen_width(&self) -> i32 {
        screen::screen_width()
    }
    fn screen_height(&self) -> i32 {
        screen::screen_height()
    }
    /// Search bounds = whole virtual screen (all monitors), not
    /// just the primary — see `screen::virtual_screen_bounds`.
    fn screen_bounds(&self) -> Rect {
        screen::virtual_screen_bounds()
    }
    fn monitor_rects(&self) -> Option<Vec<Rect>> {
        screen::monitor_rects()
    }
    fn capture_screen_rgb24(&self, rect: Rect) -> Option<ScreenCaptureRgb24> {
        screen::capture_screen_rgb24(rect)
    }
    fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
        screen::capture_screen_rgb24_located(rect)
    }
    fn get_pixel_rgb(&self, x: i32, y: i32) -> Option<u32> {
        screen::get_pixel_rgb(x, y)
    }
    fn get_foreground_window_rect(&self) -> Option<Rect> {
        screen::foreground_window_rect()
    }
    fn foreground_window_rect_strict(&self) -> Option<Option<Rect>> {
        screen::foreground_window_rect_strict()
    }
    /// behaviour compatibility: desktop / taskbar (`Shell_TrayWnd`) / the record-strip
    /// HWND (reference the specification compares `this.Handle`, NOT
    /// `Process.Id` like the cross-platform design). No `SHQueryUserNotificationState`
    /// fullscreen check — the specified never had one (see `window.rs` docs).
    fn is_foreground_window_special(&self) -> bool {
        window::is_foreground_window_special()
    }

    // ---- windows ----

    fn window_titles(&self) -> Vec<String> {
        // A failed enumeration would silently leave the
        // window-picker combos empty (or partial); warn once
        // instead, and forget the warning after a clean list so a
        // later failure warns again.
        let (titles, failure) = window::window_titles_checked();
        match failure {
            Some(code) => {
                let (key, msg) = window::window_titles_failure_warning(code);
                self.queue_backend_warning(key, msg);
            }
            None => self.rearm_window_enumeration_warnings(),
        }
        titles
    }
    fn foreground_window_title(&self) -> Option<String> {
        window::foreground_window_title()
    }
    fn window_exists(&self, title: &str, treat_as_regex: bool) -> bool {
        // Edit-dialog Test surface: step-limit abort keeps the
        // deduplicated stderr line, no dialog stacked on the
        // edit dialog. A clean enumeration still re-arms the
        // partial-enumeration warning on both surfaces, so a
        // Test after recovery does not leave playback's warning
        // latched (or vice versa).
        window::window_exists(
            title,
            treat_as_regex,
            None,
            Some(&|_| self.rearm_window_enumeration_warnings()),
        )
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
        window::window_exists(
            title,
            treat_as_regex,
            // Step-limit warning suppressed when a stop lands
            // during enumeration/matching.
            Some(&|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            }),
            // A clean enumeration re-arms the partial warning
            // even if a stop landed during it: the recovery is
            // real either way.
            Some(&|_| self.rearm_window_enumeration_warnings()),
        )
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
        self.warn_window_op_failure(
            window::close_window_by_title(
                title,
                treat_as_regex,
                Some(&|key, msg| {
                    if !is_stopped() {
                        self.queue_backend_warning(key, msg);
                    }
                }),
                is_stopped,
            ),
            is_stopped,
        );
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
        self.warn_window_op_failure(
            window::switch_to_window_by_title(
                title,
                treat_as_regex,
                Some(&|key, msg| {
                    if !is_stopped() {
                        self.queue_backend_warning(key, msg);
                    }
                }),
                is_stopped,
            ),
            is_stopped,
        );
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
        self.warn_window_op_failure(
            window::set_window_rect_by_title(
                title,
                treat_as_regex,
                state,
                rect,
                Some(&|key, msg| {
                    if !is_stopped() {
                        self.queue_backend_warning(key, msg);
                    }
                }),
                is_stopped,
            ),
            is_stopped,
        );
    }
    /// `WinApi.GetHWndByCaption` + `GetWindowState` + `GetWndPosition`.
    fn window_info_by_title(&self, caption: &str) -> Option<(i32, Rect)> {
        match window::window_info_by_title(caption) {
            (info, None) => {
                self.rearm_window_enumeration_warnings();
                info
            }
            (Some(info), Some(code)) => {
                // Enumeration failed partway after a match: the
                // fields fill from that match, but a later
                // matching window may have been missed — warn
                // once naming the caption instead of silently
                // presenting possibly the wrong window.
                let (_, msg) = pure::window_match_partial_enumeration_warning(caption, code);
                self.queue_backend_warning("windows-window-info-unavailable", msg);
                Some(info)
            }
            (None, Some(code)) => {
                // Enumeration failed: the caption was never
                // searched, so the form zeroing its fields must not
                // look like a not-found caption — warn once naming
                // it (the lookup message shape).
                self.queue_backend_warning(
                    "windows-window-info-unavailable",
                    pure::window_lookup_enumeration_failure(caption, code),
                );
                None
            }
        }
    }

    // ---- processes ----

    /// `IfProcessExistsCommand.FindProcessByName` via Toolhelp32 snapshot.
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
        // instead of the stderr-only log. The warning is
        // suppressed when a stop lands during
        // enumeration/matching, like the window query above,
        // and the snapshot walk itself abandons on stop
        // instead of walking the whole process list.
        process::process_exists_warned_stoppable(
            name,
            treat_as_regex,
            &|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            },
            Some(&|_| self.rearm_process_enumeration_warnings()),
            is_stopped,
        )
    }
    /// `btnTest_Click` variant — `None` on the specified throw paths.
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        process::process_exists_checked(
            name,
            treat_as_regex,
            Some(&|_| self.rearm_process_enumeration_warnings()),
        )
    }
    /// IF PROCESS EXISTS playback: checked matching, GUI warning.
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
        // A stop landing during the snapshot walk or the
        // candidate scan abandons the check (no verdict, no
        // warning, no enumeration-failure panic); the
        // warn-once GUI warning is suppressed for the abort,
        // like the WAIT FOR PROCESS form above.
        process::process_exists_checked_warned_stoppable(
            name,
            treat_as_regex,
            &|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            },
            Some(&|_| self.rearm_process_enumeration_warnings()),
            is_stopped,
        )
    }
    /// `Process.GetProcesses().Select(p => p.ProcessName)` — EditWaitProcessForm.
    fn process_names(&self) -> Vec<String> {
        // The picker combo is populated on the UI thread: an
        // enumeration failure degrades to the names collected
        // before it plus a warn-once warning instead of a panic
        // escaping the engine or a silently empty/incomplete
        // combo.
        let (names, failure) = process::process_names_checked();
        match failure {
            None => {
                self.rearm_process_enumeration_warnings();
            }
            Some(detail) => {
                let (key, msg) = process::process_names_failure_warning(&detail);
                self.queue_backend_warning(key, msg);
            }
        }
        names
    }

    // ---- misc ----

    fn is_wait_cursor(&self) -> bool {
        is_wait_cursor()
    }
    fn wait_cursor_supported(&self) -> bool {
        // `GetCursorInfo` + `IDC_WAIT` comparison above.
        true
    }
    /// `Process.Start(url)` — `UseShellExecute=true` with NO explicit
    /// verb -> `ShellExecuteW` with `lpVerb = NULL` (the shell's
    /// registered default verb, not the literal `"open"`).
    fn open_url(&self, url: &str) {
        // Like `open_file` below: the unchecked form keeps the
        // failure in the log (the checked form is what playback/UI
        // report from), matching the Linux/macOS arms.
        if let Err(e) = self.open_url_checked(url) {
            crate::err_line!(
                "openrecorder: warning: {}",
                bounded_warning_line(&format!("could not open {url}: {e}"))
            );
        }
    }
    /// OPEN WEBSITE error surface — `Process.Start(url)` throws
    /// `Win32Exception` when the shell can't launch; `ShellExecuteW`
    /// reports the same failure as a return code `<= 32` (`SE_ERR_*`).
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        // An empty target or a control character in a URL-shaped
        // one must not reach the shell (see
        // `macro_path::open_url_launch_error`), like the
        // Linux/macOS arms and `open_file_checked` below.
        if let Some(e) = crate::macro_path::open_url_launch_error(url) {
            return Err(e.to_string());
        }
        let url = crate::macro_path::unquote_pasted_path(url);
        pure::shell_execute_result(shell_execute(None, &url, None, None))
    }
    /// `Process.Start(file, args, UseShellExecute, WorkingDirectory=cwd,
    /// Verb="runas" when admin)` -> `ShellExecuteW`. `FileOpenCommand`
    /// leaves `ProcessStartInfo.Verb` EMPTY for the non-admin path, so
    /// .NET passes `lpVerb = NULL` (default verb) — NOT `"open"`.
    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        // Playback `OPEN FILE` swallows launch failure (the command
        // counts as executed), but the failure must not pass
        // silently while the macro carries on against a window that
        // never opened — unlike `OPEN URL`, which reports. Log every
        // failure like the Linux/macOS arms, and queue it for
        // the GUI once per subject: stderr alone is invisible
        // in the GUI app, and a second file failing must not be
        // suppressed by the first.
        match self.open_file_checked(path, arguments, run_as_admin) {
            Ok(()) => self.forget_backend_warning_key("open-file-failed"),
            Err(e) => self.log_and_queue_warning(
                "open-file-failed",
                pure::open_file_failure_warning(path, &e),
            ),
        }
    }
    /// UI Test launch / edit-in-editor error surface, like
    /// `open_url_checked`: `Process.Start(file)` throws
    /// `Win32Exception` when the shell can't launch (missing file,
    /// no association, declined UAC); `ShellExecuteW` reports the
    /// same failure as a return code `<= 32` (`SE_ERR_*`); the
    /// unchecked form logs/queues it instead of discarding it.
    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        // A NUL in the path or arguments would truncate at the
        // shell boundary and launch the prefix instead of the
        // target the macro shows, and a control character in a
        // URL-shaped path would be stripped by the browser and
        // open a different address (see
        // `macro_path::open_file_launch_error`): report it like any
        // other launch failure and launch nothing.
        if let Some(e) = crate::macro_path::open_file_launch_error(path, arguments) {
            return Err(e.to_string());
        }
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        // A quoted/padded target (`"C:\\dir\\app.exe"`) unwraps:
        // a quote can never be part of a Windows file name, so the
        // quoted spelling could only miss in the shell.
        let path = crate::macro_path::resolve_existing(path);
        pure::shell_execute_result(shell_execute(
            // `Some("runas")` only for admin — else NULL verb (the
            // shell's default verb, NOT the literal "open").
            pure::open_file_verb(run_as_admin),
            &path,
            Some(arguments),
            cwd.as_deref(),
        ))
    }
    /// `ShutdownCommand.DoExitWin` — enable `SeShutdownPrivilege`
    /// (AdjustTokenPrivileges) then `ExitWindowsEx(flg, 0xFFFFFFFF)`.
    /// Host codes from `commands/misc.rs`: 0=LogOff → EWX_LOGOFF(0),
    /// 2=Reboot → EWX_REBOOT|EWX_FORCE(6), else ShutDown →
    /// EWX_SHUTDOWN|EWX_FORCE(5) — the exact flag combos the specified used.
    fn shutdown_system(&self, code: i32) {
        // Host codes 0=LogOff / 2=Reboot / else ShutDown -> the exact
        // EWX_* flag combos the specified used (mapping in windows_pure).
        let flags = EXIT_WINDOWS_FLAGS(pure::shutdown_exit_flags(code));
        enable_shutdown_privilege();
        // SAFETY: plain Win32 call; dwReason uint.MaxValue like the specified.
        match unsafe { ExitWindowsEx(flags, SHUTDOWN_REASON(u32::MAX)) } {
            Ok(()) => self.forget_backend_warning_key("shutdown-failed"),
            Err(e) => {
                // A refused shutdown (privilege not held, policy)
                // used to reach stderr only — invisible in the GUI
                // app — while playback carried on as if the machine
                // were going down. Queue the first failure for the
                // GUI, like OPEN FILE; playback itself continues.
                self.queue_backend_warning(
                    "shutdown-failed",
                    pure::shutdown_failure_warning(code, &e.to_string()),
                );
            }
        }
    }
    /// `LockWorkStation()`.
    fn lock_workstation(&self) {
        // SAFETY: plain Win32 call.
        match unsafe { LockWorkStation() } {
            Ok(()) => self.forget_backend_warning_key("lock-failed"),
            Err(e) => {
                // Same stderr-only trap as shutdown above, with a
                // security flavour: the user walks away believing
                // the workstation locked. Queue it for the GUI once.
                self.queue_backend_warning(
                    "lock-failed",
                    pure::lock_failure_warning(&e.to_string()),
                );
            }
        }
    }
    /// `GetTickCount64` — only deltas are meaningful.
    fn tick_count(&self) -> i64 {
        tick_count()
    }
    /// winmm `timeBeginPeriod`/`timeEndPeriod` (Specified
    /// `WinApi.TimeBeginPeriod(2)` during record/playback).
    fn time_begin_period(&self, ms: u32) {
        time_begin_period(ms);
    }
    fn time_end_period(&self, ms: u32) {
        time_end_period(ms);
    }
    fn set_keep_awake(&self, awake: bool) {
        let mut state = self.keep_awake.lock().unwrap_or_else(|e| e.into_inner());
        if awake {
            if state.acquire() {
                drop(state);
                self.forget_backend_warning_key("keep-awake");
            } else {
                drop(state);
                self.queue_backend_warning(
                    "keep-awake",
                    "could not inhibit idle sleep/screensaver \
                     (SetThreadExecutionState failed); a long macro may \
                     be interrupted by sleep or screen lock"
                        .to_string(),
                );
            }
        } else {
            state.release();
        }
    }
    /// Win32 `BlockInput` — requires the process to have UI access;
    /// returns the API result like the specified `Native.BlockInput(b)`.
    fn block_input(&self, block: bool) -> bool {
        // SAFETY: plain Win32 call.
        let ok = unsafe { BlockInput(block) }.is_ok();
        if ok && block {
            // Blocking works again: a later refusal warns afresh
            // instead of staying latched (the Linux arm re-arms
            // through its re-block key; macOS can never block, so
            // its latch correctly never re-arms).
            self.forget_backend_warning_key("block-input-unavailable");
        }
        ok
    }
    fn last_injected_input_ms(&self) -> i64 {
        self.last_injected_ms.load(Ordering::Relaxed)
    }
    /// `RASHelper.RASDialConnection` — the interactive `RasDialDlgW`
    /// dial dialog from rasdlg.dll (the specified P/Invoked `RasDialDlg` with
    /// `CharSet.Auto` = Unicode marshaling; it did not spawn
    /// `rasdial.exe`). A P/Invoke load failure THROWS in the specified behaviour
    /// (`DllNotFoundException`/`EntryPointNotFoundException`) -> engine
    /// error; the panic here surfaces the same way through playback's
    /// `catch_unwind` -> "Error executing command".
    fn connect_vpn(&self, name: &str) {
        if let Err(e) = ras_dial_connection(name) {
            panic!("{e}");
        }
    }
    fn queue_backend_warning(&self, key: &str, msg: String) {
        // Bounded/escaped rendering for log + GUI queue; dedup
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
    fn forget_backend_warning(&self, key: &str, msg: &str) {
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(key, msg);
    }
    fn forget_backend_warning_key(&self, key: &str) {
        self.warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget_key(key);
    }
    fn take_backend_warnings(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .backend_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }
}

/// `ShutdownCommand.DoExitWin`'s privilege step:
/// `OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY|
/// TOKEN_ADJUST_PRIVILEGES)` → `LookupPrivilegeValue("SeShutdownPrivilege")`
/// → `AdjustTokenPrivileges(SE_PRIVILEGE_ENABLED)`. Best-effort like the
/// C# (every failure path just returns; `ExitWindowsEx` then fails on
/// its own).
fn enable_shutdown_privilege() {
    // SAFETY: GetCurrentProcess is a pseudo-handle; the token handle is
    // closed on every path below.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
            &mut token,
        )
        .is_err()
        {
            return;
        }
        let name = HSTRING::from("SeShutdownPrivilege");
        let mut luid = windows::Win32::Foundation::LUID::default();
        let ok = LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(name.as_ptr()), &mut luid).is_ok();
        if ok {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let _ =
                AdjustTokenPrivileges(token, false, Some(std::ptr::from_ref(&tp)), 0, None, None);
        }
        let _ = CloseHandle(token);
    }
}

// ---- rasdlg.dll FFI ------------------------------------

/// `RASDIALDLG` — rasdlg.h layout. The C# declared it `Pack = 4`, which
/// matches the real header's packing (also what the `windows` crate's
/// `Win32::NetworkManagement::Rras::RASDIALDLG` uses); `RAS_DlgNT_Dial`
/// zero-initializes everything and only sets `dwSize`.
#[repr(C, packed(4))]
struct RasDialDlgInfo {
    dw_size: u32,
    hwnd_owner: *mut c_void,
    dw_flags: u32,
    x_dlg: i32,
    y_dlg: i32,
    dw_sub_entry: u32,
    dw_error: u32,
    reserved: usize,
    reserved2: usize,
}

/// `RasDialDlgW(lpszPhonebook, lpszEntry, lpszPhoneNumber, lpInfo)` —
/// BOOL return. The `RASHelper.RASDialDlg` P/Invoke declares
/// `[DllImport("Rasdlg.dll", CharSet = CharSet.Auto)]`; `CharSet.Auto`
/// marshals strings as UTF-16 on Windows, so the CLR resolves the
/// `RasDialDlgW` entry point — NOT `RasDialDlgA`. (rasdlg.dll exports
/// both.) Binding `W` keeps non-ASCII VPN entry names intact; the `A`
/// binding plus CP_ACP conversion mangled them.
///
/// `RASDIALDLG` itself has no TCHAR/string fields — the entry name is
/// a separate `LPCWSTR` parameter, and `reserved`/`reserved2` are
/// `ULONG_PTR` — so the struct layout is identical for the A and W
/// entry points and needs no adjustment.
type RasDialDlgWFn =
    unsafe extern "system" fn(*const u16, *const u16, *const u16, *mut RasDialDlgInfo) -> i32;

/// `RASHelper.RASDialConnection(strEntryName)` →
/// `RAS_DlgNT_Dial(NULL phonebook, entry, NULL phone number)`:
/// `RasDialDlgW(NULL, entryUtf16, NULL, &info)` with `info.dwSize =
/// sizeof(RASDIALDLG)` and all other fields zero. rasdlg.dll is loaded
/// at runtime (LoadLibrary/GetProcAddress) exactly like the specified P/Invoke's
/// lazy binding; a missing DLL or export is an `Err` — the specified P/Invoke
/// throws `DllNotFoundException`/`EntryPointNotFoundException` there, so
/// the command must fail, not silently no-op.
fn ras_dial_connection(entry_name: &str) -> Result<(), String> {
    let dll = HSTRING::from("rasdlg.dll");
    // SAFETY: plain kernel32 loader calls.
    let module = unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) };
    if module == 0 {
        // Name the entry, like the dial-result errors below: the
        // bare loader error identifies none of a macro's several
        // DIAL-UP/VPN commands.
        return Err(pure::ras_dll_load_failure(
            entry_name,
            unsafe { windows::Win32::Foundation::GetLastError() }.0,
        ));
    }
    let proc_name = b"RasDialDlgW\0";
    // SAFETY: `module` is a valid HMODULE; GetProcAddress takes an ANSI
    // NUL-terminated name.
    let proc = unsafe { GetProcAddress(module, proc_name.as_ptr()) };
    if proc.is_null() {
        // SAFETY: balances LoadLibraryW.
        unsafe {
            let _ = FreeLibrary(module);
        }
        return Err(pure::ras_export_missing_failure(entry_name));
    }
    // SAFETY: rasdlg.dll's RasDialDlgW has the documented signature.
    let ras_dial_dlg: RasDialDlgWFn = unsafe { std::mem::transmute(proc) };

    // lpszPhonebook = NULL → default phone book; lpszPhoneNumber = NULL;
    // lpszEntry = UTF-16 entry name + NUL, zero-padded to 4096 units —
    // buffer construction lives in windows_pure (unit-tested
    // off-Windows). The API contract marks lpszEntry IN-only, but the
    // specified's marshaled buffer was exactly name+NUL — 4 KiB of
    // UTF-16 headroom keeps any write-back in bounds at zero cost.
    let entry = pure::ras_entry_utf16_buffer(entry_name);

    let mut info: RasDialDlgInfo = unsafe { std::mem::zeroed() };
    info.dw_size = std::mem::size_of::<RasDialDlgInfo>() as u32;
    // SAFETY: `entry` and `info` outlive the call; `info` layout matches
    // rasdlg.h (packed(4), ULONG_PTR reserved fields). The BOOL result
    // and `info.dwError` decide success: FALSE (cancel or dial/auth failure) must surface as a
    // playback error like the Linux/macOS arms, not silent success
    // while the macro runs on believing the VPN is up.
    let (established, dw_error) = unsafe {
        let established = ras_dial_dlg(
            std::ptr::null(),
            entry.as_ptr(),
            std::ptr::null(),
            std::ptr::addr_of_mut!(info),
        ) != 0;
        // Copy read of a packed field — no reference is formed.
        let dw_error = info.dw_error;
        // SAFETY: balances LoadLibraryW.
        let _ = FreeLibrary(module);
        (established, dw_error)
    };
    pure::ras_dial_result(established, dw_error, entry_name)
}
