use std::any::Any;

use crate::primitives::{HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect};

/// Shared monotonic millisecond tick — the clock domain of the
/// default [`PlatformHost::tick_count`]. Capture threads stamp
/// events with this at receipt so recorded DELAYs measure
/// event-to-event time, not handler-dispatch time.
pub(crate) fn monotonic_tick_ms() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as i64
}

/// Result of `PlatformHost::capture_screen_rgb24`: packed 24bpp RGB bytes,
/// 3 bytes per pixel R,G,B, row-major, top-left origin (mirrors the specified
/// `(int Width, int Height, byte[] Rgb24)` tuple).
///
/// ORIGIN CONTRACT: pixel (0,0) of `rgb24` SHOULD be the top-left pixel
/// of the `Rect` passed to [`PlatformHost::capture_screen_rgb24`]. This
/// struct carries no origin field, so consumers that need absolute
/// coordinates must go through
/// [`PlatformHost::capture_screen_rgb24_located`] (bead
/// open-recorder-rs-74h): backends that cannot honor the exact rect
/// either return `None` or override the located variant to report the
/// true (possibly clamped/shifted) origin — the macOS monitor-union
/// clamp is the live example (internal notes C6/BH1). w9-low-triage
/// screen-image F3 chose a documented contract over a struct field;
/// BL1 added the reporting path without changing this struct (its
/// literal construction sites are frozen).
#[derive(Debug, Clone)]
pub struct ScreenCaptureRgb24 {
    pub width: i32,
    pub height: i32,
    pub rgb24: Vec<u8>,
}

/// A [`ScreenCaptureRgb24`] plus the global-screen coordinates of its
/// pixel (0,0) — the capture ORIGIN (bead open-recorder-rs-74h /
/// internal notes BH1(a)). `capture_screen_rgb24`'s contract says the
/// buffer's (0,0) is the requested rect's top-left, but backends that
/// legitimately clamp/shift (the macOS monitor-union clamp, the test
/// mock's fixture crop) cannot honor that for partially off-screen
/// regions; this type lets them report where the pixels actually came
/// from so match->cursor math stays correct.
#[derive(Debug, Clone)]
pub struct ScreenCapture {
    /// Global-screen x of `image`'s pixel (0,0).
    pub origin_x: i32,
    /// Global-screen y of `image`'s pixel (0,0).
    pub origin_y: i32,
    pub image: ScreenCaptureRgb24,
}

/// RAII handle returned by `PlatformHost::watch_any_input`. Dropping it must
/// stop the watch (implementation of the `IDisposable` returned by `Host.WatchAnyInput`).
pub trait InputWatch: Send {}

impl<T: Send> InputWatch for T {}

/// Port of the `Host` static delegate bag: every OS service the
/// engine needs, with `None`-equivalent defaults so unsupported operations
/// are no-ops / empty results — matching the specified `?.Invoke()` null checks.
/// All coordinates are global screen pixels, top-left origin.
///
/// Every method takes `&self` (the specified bag is a static delegate set with no
/// locks): implementations keep mutable state behind interior mutability so
/// the engine can share one `Arc<dyn PlatformHost>` between the playback
/// worker and the mouse-poll thread without a mutex serialising them.
pub trait PlatformHost: Send + Sync {
    // ---- cursor / mouse ----
    fn set_cursor_pos(&self, _x: i32, _y: i32) {}
    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        None
    }
    /// Inject a mouse button/wheel event at the current cursor position.
    /// `delta` is the wheel delta in WHEEL_DELTA (120) units already applied.
    fn send_mouse_button(&self, _code: MouseEventCodes, _delta: i32) {}
    fn mouse_buttons_swapped(&self) -> bool {
        false
    }

    // ---- keyboard ----
    /// Inject a key event; `vk` is a Windows virtual-key code.
    fn send_key(&self, _vk: i32, _event: KeyboardEventType) {}
    /// Port of the Win32 `keybd_event` calls in `MacroCommand.SendControlV`
    /// (`WinApi.keybd_event(vk, 0, flags, 0)`): `KEYEVENTF_EXTENDEDKEY`
    /// (flags bit 0) is forced on EVERY event — including 'V' (0x56),
    /// which is NOT in the normal extended-VK ranges that
    /// [`send_key`](Self::send_key) uses — and the scan code argument is
    /// always 0 (`bScan=0`). `keybd_event` itself lowers to `SendInput`
    /// with `wScan = bScan` and no `KEYEVENTF_SCANCODE`, so the scan code
    /// is ignored by the system either way; 0 matches the specified behaviour
    /// argument exactly.
    ///
    /// The default forwards to [`send_key`](Self::send_key): backends
    /// without a `keybd_event` distinction (macOS CGEvent posting already
    /// emits the equivalent modifier+key chord, headless, mock) keep
    /// working unchanged. The Windows backend overrides this to emit the
    /// forced-extended/zero-scan `KEYBDINPUT`s faithfully.
    fn send_keybd_event(&self, vk: i32, event: KeyboardEventType) {
        self.send_key(vk, event);
    }
    /// VK code of the "primary" shortcut modifier used by the clipboard
    /// chords (`SendControlV`: the specified specified hardcodes VK_LCONTROL).
    /// Defaults to VK_LCONTROL; macOS overrides to VK_LWIN so the chord
    /// becomes Cmd+V (kVK_Command) — Control+V is not paste on macOS.
    fn shortcut_modifier_vk(&self) -> i32 {
        0xA2 // VK_LCONTROL
    }
    /// Register a global hotkey; callback fires on the host's input thread.
    /// Implementations MUST contain panics in the callback — it may run
    /// on an input-hook/tap thread where unwinding is UB (Windows/macOS
    /// backends already wrap dispatch in `catch_unwind`).
    fn try_register_hotkey(
        &self,
        _vk: i32,
        _mods: HotkeyModifiers,
        _on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        false
    }
    fn unregister_hotkey(&self, _vk: i32, _mods: HotkeyModifiers) {}
    fn unregister_hotkeys(&self) {}
    /// Watch for any user input; the callback fires once on the first event.
    /// Returning `None` means unsupported (`WatchAnyInput` null).
    fn watch_any_input(&self, _on_input: Box<dyn FnMut() + Send>) -> Option<Box<dyn InputWatch>> {
        None
    }
    /// Watch physical mouse-move events (`PauseOnMouse`'s mouse-only
    /// `SystemHook`): `on_move` fires once per move event with the
    /// event's tick (`tick_count` domain), until the returned watch is
    /// dropped. Self-injected moves must NOT be reported — the specified behaviour
    /// hook never saw its own `SetCursorPos` moves, so a backend whose
    /// injection path is visible to its hook (Windows `SendInput` sets
    /// `LLMHF_INJECTED`) filters those out. Returning `None` means no
    /// event source; the engine falls back to its 15 ms cursor poll
    /// (internal notes D5).
    fn watch_mouse_moves(
        &self,
        _on_move: Box<dyn FnMut(i64) + Send>,
    ) -> Option<Box<dyn InputWatch>> {
        None
    }

    // ---- clipboard (text) ----
    fn clipboard_get_text(&self) -> Option<String> {
        None
    }
    fn clipboard_set_text(&self, _text: &str) {}
    fn clipboard_clear(&self) {}
    /// The `GetOpenClipboardWindow` contention gate inside
    /// `ClipboardHelper.SetClipboardValue`:
    /// poll until no process has the clipboard open, giving up after
    /// ~1 s (21 × 50 ms). `false` = the clipboard stayed contended —
    /// the specified `return`s WITHOUT writing, a terminal outcome with NO
    /// retry (`set_clipboard_value` must not re-enter the write path).
    /// Only meaningful for `set_clipboard_value`; the plain
    /// `ClipboardHelper.SetClipboard`/`EmptyClipboard` paths open the
    /// clipboard once with no gate. Default `true` = no contention
    /// concept (macOS NSPasteboard, headless, mock).
    fn clipboard_wait_for_free(&self) -> bool {
        true
    }
    /// ONE write attempt of `Clipboard.SetDataObject(value, copy, 20,
    /// 150)` — the OleSetClipboard-equivalent
    /// publish. Returns `false` ONLY when the backend knows the write
    /// could not be issued at all (the clipboard would not open —
    /// OleSetClipboard's `CLIPBRD_E_CANT_OPEN`); `set_clipboard_value`
    /// then retries up to 20×150 ms exactly like the desktop UI'
    /// `retryTimes`/`retryDelay`. `true` = the write was issued;
    /// per-format `SetClipboardData` results are unobservable, matching
    /// the specified behaviour which ignores them (and the desktop UI, whose OLE publish
    /// swallows per-format failures). There is deliberately NO read-back
    /// anywhere in this path — a concurrent clipboard change is never
    /// detected or overwritten (w8-clipboard-cmds F1).
    ///
    /// The default delegates to [`clipboard_set_text`](Self::clipboard_set_text)
    /// and reports success — backends without a fallible set (macOS
    /// arboard callers that ignore the `Result`, headless, mock) keep
    /// fire-and-forget behavior. Real backends override to surface the
    /// open/write failure.
    fn clipboard_try_set_text(&self, text: &str) -> bool {
        self.clipboard_set_text(text);
        true
    }
    /// Snapshot/restore of ALL clipboard formats (opaque payload). `None`
    /// means unsupported; ClipboardHelper falls back to text-only.
    fn clipboard_snapshot_formats(&self) -> Option<Box<dyn Any + Send>> {
        None
    }
    fn clipboard_restore_formats(&self, _snapshot: Box<dyn Any + Send>) {}

    // ---- screen ----
    /// Absolute right/bottom clamp bound. On Windows this is the PRIMARY
    /// display size (`Screen.PrimaryScreen.Bounds` compatibility); on macOS the
    /// monitor-union edge (documented C6/AE2 improvement). Engine clamps
    /// (`FIND PIXEL`/`IF PIXEL` full-screen defaults) consume this; UI
    /// placement code that needs primary-display semantics must use
    /// [`primary_screen_width`](Self::primary_screen_width) instead.
    fn screen_width(&self) -> i32 {
        0
    }
    fn screen_height(&self) -> i32 {
        0
    }
    /// Absolute bounds `(left, top, right, bottom)` — right/bottom
    /// EXCLUSIVE — of the region engine screen searches may cover, in
    /// global screen coords (bead open-recorder-rs-0uv / internal notes
    /// BJ3). The C# reference only ever sees `Screen.PrimaryScreen.Bounds`
    /// at origin (0,0); the macOS C6/AE2 monitor-union improvement
    /// exposes a union whose origin can be NEGATIVE (displays left of /
    /// above the primary), so `screen_width`/`screen_height` alone —
    /// right/bottom edges under an assumed 0 origin — cannot express it.
    /// FIND PIXEL / IF PIXEL clamps, FIND IMAGE / IF IMAGE default
    /// regions and cursor parking consume THIS rect; single-pixel reads
    /// (`get_pixel_rgb`) stay unclamped like the specified behaviour.
    ///
    /// Default `(0, 0, screen_width(), screen_height())` — exact for
    /// backends whose searchable area is the 0-origin primary display
    /// (Windows `GetSystemMetrics`, headless, mock). The macOS backend
    /// overrides with the true monitor-union rect.
    fn screen_bounds(&self) -> Rect {
        Rect::new(0, 0, self.screen_width(), self.screen_height())
    }
    /// True only when EMPTY [`screen_bounds`](Self::screen_bounds)
    /// may become real after a first capture — the Wayland portal
    /// backend before its session is established (consent), where a
    /// geometry query must not pop consent by itself but a screen
    /// SEARCH command may establish the session. Screen searches
    /// probe one 1x1 capture to establish exactly when this is
    /// true; when false, empty bounds mean "no screen" and searches
    /// take the not-found path without attempting a capture.
    fn screen_bounds_may_establish_lazily(&self) -> bool {
        false
    }
    /// Individual monitor rects (right/bottom EXCLUSIVE) in global
    /// screen coords, when the backend can enumerate them. The
    /// [`screen_bounds`](Self::screen_bounds) bounding box of
    /// offset monitors includes DEAD ZONES no display covers;
    /// captures report those pixels black, so a dark FIND PIXEL /
    /// FIND IMAGE needle (or IF PIXEL COLOR black) would match
    /// there and move the cursor to a point no monitor shows.
    /// Screen searches mask candidates against these rects.
    /// `None` = unknown (enumeration unsupported/failed, or a
    /// lazy backend not yet established — a geometry query must
    /// not pop consent): searches then keep the bounding-box
    /// behaviour rather than failing. `Some` must be non-empty
    /// and complete; a partial list would mask real pixels.
    fn monitor_rects(&self) -> Option<Vec<Rect>> {
        None
    }
    /// `Screen.PrimaryScreen.Bounds` width/height — the MAIN display
    /// only, 0-origin. Window centering, strip placement and overlay
    /// sizing use these; they must NOT see secondary-monitor extents.
    /// Defaults to [`screen_width`](Self::screen_width) for backends
    /// where the primary display is the only display (Windows
    /// `GetSystemMetrics`, headless).
    fn primary_screen_width(&self) -> i32 {
        self.screen_width()
    }
    fn primary_screen_height(&self) -> i32 {
        self.screen_height()
    }
    /// `Screen.PrimaryScreen.Bounds` top-left in global screen
    /// coords. (0,0) on Windows/macOS (the primary display anchors
    /// the coordinate space) and headless; on Linux X11 the root
    /// origin is the monitor-union top-left, so a primary display
    /// right of / below a secondary sits at a non-zero offset.
    /// Fullscreen-overlay placement must pin to THIS origin, not
    /// (0,0), or the sheet covers the secondary monitor while the
    /// primary stays uncovered.
    fn primary_screen_origin(&self) -> (i32, i32) {
        (0, 0)
    }
    /// Whether engine screen coordinates / screen metrics are PHYSICAL
    /// pixels (Windows per-monitor-aware, Linux X11 root geometry) as
    /// opposed to logical units (macOS points, Wayland portal logical
    /// stream geometry). UI code converting between Slint logical
    /// units and engine coordinates must scale by the window scale
    /// factor exactly when this is true — keying that off `cfg!`
    /// alone mis-scales Linux X11 at >100% DPI and would mis-scale
    /// the Wayland portal path if Linux were simply added.
    fn screen_coords_physical(&self) -> bool {
        false
    }
    /// Capture `rect` (global screen coords, top-left origin) as packed
    /// RGB24. See [`ScreenCaptureRgb24`] for the origin-preservation
    /// contract: the returned buffer's (0,0) pixel is `rect`'s top-left;
    /// partial/unhonorable captures return `None`, never a shifted image.
    fn capture_screen_rgb24(&self, _rect: Rect) -> Option<ScreenCaptureRgb24> {
        None
    }
    /// Origin-aware variant of [`capture_screen_rgb24`](Self::capture_screen_rgb24)
    /// (bead open-recorder-rs-74h): returns the capture AND the
    /// global-screen coordinates of its pixel (0,0). The default reports
    /// the requested rect's top-left corner — exact for every backend
    /// that honors the no-shift contract. Backends that legitimately
    /// clamp or shift the capture (macOS monitor-union clamp, the test
    /// mock's fixture crop) MUST override this so consumers can map
    /// buffer indices back to absolute screen coordinates; overriding
    /// only `capture_screen_rgb24` while shifting would silently
    /// misplace FIND IMAGE / IF IMAGE cursor targets.
    fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
        self.capture_screen_rgb24(rect).map(|image| ScreenCapture {
            origin_x: rect.left,
            origin_y: rect.top,
            image,
        })
    }
    /// Single pixel as 0xRRGGBB.
    fn get_pixel_rgb(&self, _x: i32, _y: i32) -> Option<u32> {
        None
    }
    fn get_foreground_window_rect(&self) -> Option<Rect> {
        None
    }
    /// Tri-state implementation of the specified `GetForegroundWindow` + `GetWindowRect`
    /// pair: `None` = no foreground window (HWND 0), `Some(None)` = window
    /// exists but the rect query failed, `Some(Some(rect))` = success.
    /// `MouseCommand` needs the distinction: C# moves absolutely when there
    /// is no window but does NOT move at all when `GetWindowRect` fails.
    /// The default collapses both failure modes to `None`.
    fn foreground_window_rect_strict(&self) -> Option<Option<Rect>> {
        self.get_foreground_window_rect().map(Some)
    }
    /// True when the foreground window is the desktop, taskbar/Dock, or this
    /// app itself — recording falls back to absolute coords for those.
    fn is_foreground_window_special(&self) -> bool {
        false
    }

    // ---- windows ----
    /// Titles of visible top-level windows (window-picker combos).
    fn window_titles(&self) -> Vec<String> {
        Vec::new()
    }
    fn foreground_window_title(&self) -> Option<String> {
        None
    }
    /// True if a window whose title matches exists.
    fn window_exists(&self, _title: &str, _treat_as_regex: bool) -> bool {
        false
    }
    fn close_window_by_title(&self, _title: &str, _treat_as_regex: bool) {}
    fn switch_to_window_by_title(&self, _title: &str, _treat_as_regex: bool) {}
    /// `state`: 0 normal, 1 minimized, 2 maximized (specified codes). `rect` is
    /// applied only for the normal state; `None` = change state without
    /// moving/resizing.
    fn set_window_rect_by_title(
        &self,
        _title: &str,
        _treat_as_regex: bool,
        _state: i32,
        _rect: Option<Rect>,
    ) {
    }
    /// `WinApi.GetHWndByCaption` + `GetWindowState` + `GetWndPosition` —
    /// the `EditMoveWndForm.btnGetWndPos` probe. `caption` uses the
    /// button's hardcoded non-regex match (OrdinalIgnoreCase equality or
    /// `Like` wildcard — NOT the dialog's TreatAsRegex checkbox).
    /// Returns `(state, rect)` with `state` in the stored
    /// `MoveWindowCommand.state` codes (0 normal, 1 minimized,
    /// 2 maximized); `rect` is the window bounds and is only applied
    /// for the normal state, like the specified early returns.
    /// `None` = no matching window.
    fn window_info_by_title(&self, _caption: &str) -> Option<(i32, Rect)> {
        None
    }

    // ---- processes ----
    fn process_exists(&self, _name: &str, _treat_as_regex: bool) -> bool {
        false
    }
    /// `btnTest_Click`-safe variant of [`process_exists`](Self::process_exists):
    /// `None` where the specified `FindProcessByName` throws (invalid regex
    /// pattern) — `BaseEditIfForm.btnTest_Click`'s catch-all maps it to
    /// "Error. Could not test the IF command." An empty stripped name
    /// does NOT throw: .NET's full-scan fallback matches every process
    /// (wave-39 BB-fix). The default wraps `process_exists` in
    /// `catch_unwind`; the real backends override with the
    /// non-panicking matcher so the panic hook stays silent.
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.process_exists(name, treat_as_regex)
        }))
        .ok()
    }
    /// Playback variant of [`process_exists_checked`](Self::process_exists_checked)
    /// for IF PROCESS EXISTS: identical matching and `None` contract,
    /// but a pattern using .NET-only syntax no engine here can
    /// evaluate queues the warn-once GUI warning
    /// ([`queue_backend_warning`](Self::queue_backend_warning))
    /// instead of the stderr-only log the btnTest path keeps (a
    /// queued dialog would stack on the edit dialog there, while
    /// stderr is invisible to a GUI playback user). The default
    /// delegates to the checked variant — headless hosts keep the
    /// deduplicated stderr line; GUI backends override.
    fn process_exists_checked_for_playback(
        &self,
        name: &str,
        treat_as_regex: bool,
    ) -> Option<bool> {
        self.process_exists_checked(name, treat_as_regex)
    }
    /// Running process names without the ".exe" suffix — feeds the
    /// EditWaitProcessForm dropdown (`Process.GetProcesses().Select(
    /// p => p.ProcessName)`). Default empty like the other unsupported ops.
    fn process_names(&self) -> Vec<String> {
        Vec::new()
    }

    // ---- misc ----
    fn is_wait_cursor(&self) -> bool {
        false
    }
    /// Whether [`is_wait_cursor`](Self::is_wait_cursor) can ever
    /// report true on this host. `false` (the default) means the
    /// platform has no wait-cursor query at all — macOS exposes no
    /// public API for another app's busy cursor, the Wayland portal
    /// has no cursor query, headless hosts have no cursor — so
    /// `WAIT FOR CURSOR` would silently no-op and the macro would
    /// race ahead while the target app is still busy. The command
    /// warns once instead of pretending the wait happened; real
    /// backends with a query (Windows `GetCursorInfo`, X11 XFixes
    /// cursor name) override this to `true`.
    fn wait_cursor_supported(&self) -> bool {
        false
    }
    fn open_url(&self, _url: &str) {}
    /// `OPEN WEBSITE` error surface: the specified `Process.Start(url)` throws
    /// `Win32Exception` on launch failure (unhandled -> engine error).
    /// Defaults to assuming success for hosts with no launcher; the
    /// real backends override it, and both `OPEN WEBSITE` and the UI
    /// link paths (Help/purchase/upgrade) report its failure.
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        self.open_url(url);
        Ok(())
    }
    /// `run_as_admin` is ignored on platforms without an equivalent.
    fn open_file(&self, _path: &str, _arguments: &str, _run_as_admin: bool) {}
    /// UI launch error surface (File Open Test launch, edit-in-editor):
    /// `Process.Start(file)` throws `Win32Exception` when no handler /
    /// the target is missing, and the dialog stays open. Defaults to
    /// assuming success for hosts with no launcher; the real backends
    /// override it. Playback `OPEN FILE` keeps the unchecked
    /// `open_file` — the specified wraps it in `try { } catch { }`.
    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        self.open_file(path, arguments, run_as_admin);
        Ok(())
    }
    /// 1=shutdown 2=reboot 0=logout (specified ShutdownSystem codes).
    fn shutdown_system(&self, _code: i32) {}
    fn lock_workstation(&self) {}
    /// Millisecond tick count; only deltas are meaningful. Defaults to a
    /// monotonic `Instant` clock — epoch millis can step backward on an
    /// NTP correction, which would corrupt recorded DELAYs on hosts that
    /// use this default (HeadlessHost/Linux, tests).
    fn tick_count(&self) -> i64 {
        monotonic_tick_ms()
    }
    /// winmm timeBeginPeriod/timeEndPeriod — raises timer resolution during
    /// playback. No-op on non-Windows.
    fn time_begin_period(&self, _ms: u32) {}
    fn time_end_period(&self, _ms: u32) {}
    /// Hold (`true`) or release (`false`) a keep-awake request: while
    /// held, the OS must not idle-sleep, blank the display or engage
    /// the screensaver/lock. Playback acquires it for the whole run —
    /// injected input resets the idle timer only while commands are
    /// actually injecting, so a long DELAY / WAIT FOR / WAIT FOR USER
    /// otherwise lets the machine sleep or lock mid-macro and the
    /// remaining commands inject into a lock screen (or not at all).
    /// Best-effort: a backend that cannot inhibit (no session bus, no
    /// logind) degrades to a no-op rather than failing playback.
    /// Calls pair up per run but several engines may share one host,
    /// so backends refcount. The request must NOT block an explicit
    /// shutdown/logoff (the SHUTDOWN command still has to work).
    fn set_keep_awake(&self, _awake: bool) {}
    /// Block/unblock physical keyboard+mouse input (Win32 BlockInput).
    /// Returns whether the call succeeded; default false = unsupported.
    fn block_input(&self, _block: bool) -> bool {
        false
    }
    /// Tick count of the last input event WE injected (playback). Used by the
    /// pause-on-mouse poller to ignore self-inflicted cursor moves.
    fn last_injected_input_ms(&self) -> i64 {
        0
    }
    /// Connect a dial-up/VPN entry by name (RASConnect command).
    fn connect_vpn(&self, _name: &str) {}
    /// Drain one-time backend degradation warnings (e.g. a Wayland
    /// portal consent denial that turned input/capture/hotkeys
    /// into no-ops). The GUI polls this on its tick and surfaces
    /// each warning once (dialog + status); headless callers may
    /// ignore it — backends also log to stderr. Default: none.
    fn take_backend_warnings(&self) -> Vec<String> {
        Vec::new()
    }
    /// Queue a one-time backend degradation warning for the GUI
    /// (drained by [`take_backend_warnings`](Self::take_backend_warnings)),
    /// deduplicated by `key` for the host's lifetime, and log it to
    /// stderr. Engine code that discovers a host capability is
    /// missing mid-playback (e.g. input blocking refused) reports
    /// through here instead of discarding the failure: stderr alone
    /// is invisible to GUI users, who would otherwise believe the
    /// feature worked. The default only logs — headless hosts,
    /// whose user is at a terminal; the GUI backends override to
    /// also queue for the dialog/status surface. Callers may report
    /// the same degradation on every occurrence (a WAIT command in
    /// a loop, a repeated failed launch), so the default must
    /// deduplicate too or a headless run spams stderr per command:
    /// with no per-host state to key on it claims each `key` once
    /// per process, the headless analogue of the GUI backends'
    /// per-host set.
    /// `key` is usually a static degradation kind, but may carry a
    /// bounded dynamic part (e.g. the unmatchable regex pattern) so
    /// distinct causes each warn once instead of the first one
    /// suppressing the rest; callers must not mint keys unboundedly.
    fn queue_backend_warning(&self, key: &str, msg: String) {
        static WARNED_KEYS: std::sync::LazyLock<
            std::sync::Mutex<std::collections::HashSet<String>>,
        > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        if claim_warning_key(&WARNED_KEYS, key) {
            crate::err_line!("openrecorder: warning: {msg}");
        }
    }
}

/// Claim `key` in a warned-keys set: `true` only for the first
/// claim, so a warning surface (GUI queue or stderr) shows each
/// degradation once however often the failing command runs. A
/// poisoned lock still claims correctly — a panicked warner must
/// not turn every later warning into a repeat.
pub(crate) fn claim_warning_key(
    warned: &std::sync::Mutex<std::collections::HashSet<String>>,
    key: &str,
) -> bool {
    warned
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string())
}

/// Port of `IPlaybackHost`: callbacks the playback engine
/// needs from the UI host. Kept separate from `PlatformHost` exactly like the
/// C# split between the static `Host` bag and `PlayList.Host`.
pub trait PlaybackHost: Send {
    fn is_stopped(&self) -> bool;
    /// Whether playback is currently paused (pause hotkey / strip
    /// button / pause-on-mouse). The worker only parks at command
    /// boundaries, so a long-running WAIT polls this to freeze its
    /// deadline and condition checks while paused instead of timing
    /// out or consuming its condition behind the "Paused" status.
    /// Default `false`: hosts that never pause (direct command
    /// execution in tests) keep the plain wait behaviour; the
    /// engine's `PlaybackProxy` reports the real flag.
    fn is_paused(&self) -> bool {
        false
    }
    fn pause_playback(&mut self);
    /// `PAUSE PLAYBACK` dispatch: returns `true` when the host already
    /// satisfied the pause itself (e.g. a terminal host that blocked
    /// until the user pressed Enter to resume), so the engine must NOT
    /// also park in its paused state — nobody would resume it. The
    /// default delegates to `pause_playback` and reports `false`:
    /// GUI/runner hosts pause the engine (directly or via the proxy)
    /// and their strip/hotkey resumes it.
    fn pause_playback_handled(&mut self) -> bool {
        self.pause_playback();
        false
    }
    fn resume_playback(&mut self);
    fn stop_playback(&mut self);
    fn pause_play_wait_for_user(&mut self);
    /// Claim the WAIT FOR USER bracket: returns `false` without
    /// arming anything when playback is already paused, so the
    /// command can freeze and retry instead of arming the
    /// watch/chords underneath a pause that landed after its entry
    /// freeze check. The engine's `PlaybackProxy` makes the claim
    /// atomic against `pause()` (a pause either lands before the
    /// claim and freezes the wait, or after it and is dropped like
    /// a click on the disabled pause button). Hosts without an
    /// engine pause state claim unconditionally.
    fn try_pause_play_wait_for_user(&mut self) -> bool {
        self.pause_play_wait_for_user();
        true
    }
    fn resume_play_wait_for_user(&mut self);
    fn show_message(&self, _text: &str) {}
    /// `MessageBox.Show(text, caption)` — `show_message` with an explicit
    /// C# caption. Defaults to `show_message` (caption dropped) so mock
    /// hosts keep recording the text.
    fn show_message_captioned(&self, text: &str, _caption: &str) {
        self.show_message(text);
    }
    /// `TopMostMessageBox` — the specified `MESSAGE BOX` command's modal OK
    /// dialog BLOCKS the playback thread until dismissed. Hosts with a
    /// real UI should block on a reply channel like `confirm_yes_no`;
    /// the default falls back to the non-blocking `show_message`.
    fn show_message_blocking(&self, text: &str) {
        self.show_message(text);
    }
    /// Yes/No dialog; returns true on Yes.
    fn confirm_yes_no(&self, _text: &str) -> bool {
        false
    }
    fn prompt_string(&self, _text: &str, _multiline: bool) -> String {
        String::new()
    }
    fn prompt_int(&self, _text: &str, default_value: i32) -> i32 {
        default_value
    }
    /// Marshal work onto the UI thread (no-op if already there).
    fn run_on_ui_thread(&self, _action: Box<dyn FnOnce() + Send>) {}
    /// Record a key event a command just injected (KEYBOARD, the
    /// Ctrl+V paste sequence), so the playback engine can release
    /// keys still held when playback stops/finishes between a
    /// KeyDown and its KeyUp (abort mid-press). Default: not
    /// tracked (direct command execution outside the engine).
    fn note_injected_key(&mut self, _vk: i32, _event: KeyboardEventType) {}
    /// VKs the macro currently holds down (a noted KeyDown with no
    /// matching KeyUp yet), in press order. The paste chord reads
    /// this so a macro-held modifier neither turns Ctrl+V into a
    /// different chord nor gets released out from under the macro.
    /// Default: nothing tracked (direct command execution outside
    /// the engine, where no held state exists).
    fn held_injected_keys(&self) -> Vec<i32> {
        Vec::new()
    }
    /// Mouse counterpart of [`note_injected_key`](Self::note_injected_key):
    /// a stop/finish mid-drag must not leave the button held.
    fn note_injected_mouse_button(&mut self, _code: MouseEventCodes) {}
}

#[cfg(test)]
mod tests {
    use super::claim_warning_key;
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[test]
    fn claim_warning_key_claims_each_key_once() {
        // The warn-once contract behind every backend-warning
        // surface: first claim shows, repeats (a WAIT command in a
        // loop, a repeated failed launch) stay silent, and a
        // different degradation still gets its own warning.
        let warned = Mutex::new(HashSet::new());
        assert!(claim_warning_key(&warned, "wait-cursor-unsupported"));
        assert!(!claim_warning_key(&warned, "wait-cursor-unsupported"));
        assert!(claim_warning_key(&warned, "open-file-failed"));
        assert!(!claim_warning_key(&warned, "open-file-failed"));
    }
}
