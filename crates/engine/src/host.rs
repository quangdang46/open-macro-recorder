use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
/// Outcome of a size-bounded clipboard read
/// ([`PlatformHost::clipboard_get_text_capped`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardTextRead {
    /// The clipboard text, within the cap. `Some("")` is an
    /// empty or non-text clipboard that was read successfully;
    /// `None` is a failed read (no clipboard backend, the
    /// clipboard would not open, an advertised text format could
    /// not be fetched/decoded) — exactly as
    /// [`PlatformHost::clipboard_get_text`]. The two must not
    /// collapse: a snapshot of `Some("")` restores the empty
    /// state quietly, while `None` retained nothing to restore
    /// and the TYPE TEXT dance warns about the loss.
    Text(Option<String>),
    /// The clipboard holds text past the cap; it was not returned
    /// (and, on backends that can tell up front, never allocated).
    TooLarge,
}

/// Outcome of a size-bounded all-formats clipboard snapshot
/// ([`PlatformHost::clipboard_snapshot_formats_capped`]).
pub enum ClipboardFormatsSnapshot {
    /// All-formats snapshots are unsupported on this backend;
    /// the caller falls back to a text-only snapshot — quietly
    /// for a text-only clipboard, degraded with a warning when
    /// [`PlatformHost::clipboard_has_non_text_content`] proves
    /// non-text formats would be lost.
    Unsupported,
    /// Opaque all-formats snapshot payload, within the cap.
    Snapshot(Box<dyn Any + Send>),
    /// All-formats snapshots are supported, but this one could
    /// not be taken faithfully: the clipboard would not open,
    /// enumeration failed part-way, or at least one enumerated
    /// format could not be copied. No partial payload is
    /// retained — restoring one would silently drop the missing
    /// formats — so the caller falls back to the text channel
    /// and warns that the previous contents may not come back
    /// in full, instead of the loss passing as a clean restore.
    Partial,
    /// The formats' total payload passes the cap; no snapshot was
    /// retained (on backends that know each format's size before
    /// copying it, the oversize payload was never copied either).
    TooLarge,
}

pub trait PlatformHost: Send + Sync {
    // ---- cursor / mouse ----
    fn set_cursor_pos(&self, _x: i32, _y: i32) {}
    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        None
    }
    /// Inject a mouse button/wheel event at the current cursor position.
    /// `delta` is the wheel delta in WHEEL_DELTA (120) units already applied.
    fn send_mouse_button(&self, _code: MouseEventCodes, _delta: i32) {}
    /// ONE mouse-button injection attempt, the checked counterpart
    /// of [`send_mouse_button`](Self::send_mouse_button) for the
    /// held-input cleanup: returns `false` ONLY when the backend
    /// knows the event did not land (the injection call itself
    /// failed) so the caller keeps the button in its held registry
    /// and a later cleanup pass retries the release instead of
    /// believing a still-held button was let go. Codes that inject
    /// nothing on this backend (move/other) report `true`: there
    /// is nothing to retry. A press/click/wheel step on a session
    /// granted no pointer device reports `false` (it is known not
    /// to have landed, and the plain path queues a partial-grant
    /// warning instead of silently no-opping); its release stays
    /// `true`, since the matching press could not have landed
    /// through this route either. The default delegates to
    /// `send_mouse_button` and
    /// reports success — headless, mock and other fire-and-forget
    /// hosts keep their no-op semantics. Real backends override to
    /// surface the injection failure (their plain path keeps its
    /// existing warnings).
    fn send_mouse_button_checked(&self, code: MouseEventCodes, delta: i32) -> bool {
        self.send_mouse_button(code, delta);
        true
    }
    fn mouse_buttons_swapped(&self) -> bool {
        false
    }

    // ---- keyboard ----
    /// Inject a key event; `vk` is a Windows virtual-key code.
    fn send_key(&self, _vk: i32, _event: KeyboardEventType) {}
    /// ONE key injection attempt, the checked counterpart of
    /// [`send_key`](Self::send_key) for the held-input cleanup:
    /// returns `false` ONLY when the backend knows the event did
    /// not land (the injection call itself failed) so the caller
    /// keeps the key in its held registry and a later cleanup pass
    /// retries the release instead of believing a still-held key
    /// was let go. A VK with no mapping on this backend reports
    /// `true`: its press could not have landed either, so there is
    /// nothing to retry. A press on a session granted no keyboard
    /// device reports `false` (the paste chord must warn that
    /// nothing pasted, not carry on as if it had); its release
    /// stays `true`, like the unmapped case. The default
    /// delegates to `send_key` and
    /// reports success — headless, mock and other fire-and-forget
    /// hosts keep their no-op semantics. Real backends override to
    /// surface the injection failure (their plain path keeps its
    /// existing warnings).
    fn send_key_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
        self.send_key(vk, event);
        true
    }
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
    /// Checked counterpart of [`send_keybd_event`](Self::send_keybd_event),
    /// same contract as [`send_key_checked`](Self::send_key_checked).
    /// The default delegates to `send_keybd_event` and reports
    /// success, like the other checked variants; backends whose
    /// keybd path can fail (or that route it through a checked
    /// `send_key`) override to surface the failure.
    fn send_keybd_event_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
        self.send_keybd_event(vk, event);
        true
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
    /// Current clipboard text. `Some("")` = read successfully,
    /// clipboard empty or holding no text; `None` = the read
    /// failed (no backend, would not open, advertised text
    /// unfetchable/undecodable). Backends must not fold a failed
    /// read into `Some("")`: snapshot/restore treats the two
    /// differently (quiet empty restore vs. warned loss).
    fn clipboard_get_text(&self) -> Option<String> {
        None
    }
    /// [`Self::clipboard_get_text`] bounded to `max_bytes` of UTF-8:
    /// a clipboard past the cap reports
    /// [`ClipboardTextRead::TooLarge`] instead of its text, so a
    /// caller with a size limit (editor paste) can tell the user
    /// rather than treating an oversize clipboard as empty.
    /// Backends that know the size before allocating (Windows
    /// HGLOBAL scan, Wayland portal drain, X11 property-size peek
    /// / INCR abort) override this and never materialize the
    /// oversize text in this process; macOS checks the fetched
    /// `NSData` length before converting to `String` (the
    /// pasteboard offers no size query without fetching). The
    /// default reads first and checks after, which still bounds
    /// what the caller retains but not the transient allocation.
    fn clipboard_get_text_capped(&self, max_bytes: usize) -> ClipboardTextRead {
        match self.clipboard_get_text() {
            Some(text) if text.len() > max_bytes => ClipboardTextRead::TooLarge,
            other => ClipboardTextRead::Text(other),
        }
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
    /// ONE clear attempt, the [`clipboard_try_set_text`](Self::clipboard_try_set_text)
    /// counterpart for CLEAR CLIPBOARD. Returns `false` ONLY when the
    /// backend knows the clear could not be issued (the clipboard would
    /// not open, the empty/write call failed) so the previous contents
    /// are still in place; the command caller then queues a one-time
    /// warning instead of leaving the failure silent.
    ///
    /// The default delegates to [`clipboard_clear`](Self::clipboard_clear)
    /// and reports success — backends without a fallible clear, test
    /// doubles, and the headless host (whose clear is an intentional
    /// no-op: there is no clipboard to clear) keep fire-and-forget
    /// behavior and never warn. Real backends override to surface the
    /// open/write failure.
    fn clipboard_try_clear(&self) -> bool {
        self.clipboard_clear();
        true
    }
    /// Snapshot/restore of ALL clipboard formats (opaque payload). `None`
    /// means unsupported; ClipboardHelper falls back to text-only.
    fn clipboard_snapshot_formats(&self) -> Option<Box<dyn Any + Send>> {
        None
    }
    /// [`Self::clipboard_snapshot_formats`] bounded to `max_bytes`
    /// of total format payload: a clipboard past the cap reports
    /// [`ClipboardFormatsSnapshot::TooLarge`] instead of its
    /// snapshot, so the TYPE TEXT dance can skip (or degrade) the
    /// restore with a warning rather than materializing a
    /// several-hundred-MB clipboard — every format duplicated —
    /// just to put it back seconds later. Backends that know a
    /// format's size before copying it (Windows HGLOBAL sizes)
    /// override this and never copy the oversize payload. The
    /// default delegates to the uncapped snapshot, which still
    /// bounds nothing for a custom host; every shipped backend
    /// either overrides this or has no all-formats snapshot.
    fn clipboard_snapshot_formats_capped(&self, _max_bytes: usize) -> ClipboardFormatsSnapshot {
        match self.clipboard_snapshot_formats() {
            Some(snapshot) => ClipboardFormatsSnapshot::Snapshot(snapshot),
            None => ClipboardFormatsSnapshot::Unsupported,
        }
    }
    fn clipboard_restore_formats(&self, _snapshot: Box<dyn Any + Send>) {}
    /// ONE snapshot-restore attempt of the text fallback, the
    /// [`clipboard_try_clear`](Self::clipboard_try_clear) counterpart
    /// for the TYPE TEXT dance's tail. Returns `false` ONLY when the
    /// backend knows the restore write could not be issued, so the
    /// clipboard no longer holds the user's previous contents (it
    /// holds the typed text, or the cleared state); the dance then
    /// queues a one-time warning instead of losing the snapshot
    /// silently. Unlike `clipboard_try_set_text` this is a single
    /// best-effort attempt with no caller retry loop, so a backend
    /// may keep the plain set's brief open-retry.
    ///
    /// The default delegates to [`clipboard_set_text`](Self::clipboard_set_text)
    /// and reports success — backends without a fallible set, test
    /// doubles, and the headless host keep fire-and-forget behavior
    /// and never warn. Real backends override to surface the
    /// open/write failure (with any inner report suppressed, so the
    /// failure warns once, at the dance).
    fn clipboard_try_restore_text(&self, text: &str) -> bool {
        self.clipboard_set_text(text);
        true
    }
    /// ONE snapshot-restore attempt of an all-formats snapshot, the
    /// [`clipboard_try_restore_text`](Self::clipboard_try_restore_text)
    /// counterpart. `false` = the backend knows the restore did
    /// not land in full (the clipboard would not open, the empty
    /// failed, or at least one snapshotted format could not be
    /// re-published), so a partial restore warns instead of
    /// passing as a clean one. The default delegates to
    /// [`clipboard_restore_formats`](Self::clipboard_restore_formats)
    /// and reports success.
    fn clipboard_try_restore_formats(&self, snapshot: Box<dyn Any + Send>) -> bool {
        self.clipboard_restore_formats(snapshot);
        true
    }
    /// Opaque clipboard change counter: a value that changes
    /// whenever the clipboard contents are replaced — by any
    /// app, in any format, including a re-copy whose plain text
    /// is identical to what was there (rich text over the same
    /// text, one image over another) and including this
    /// process's own writes and clears. Only equality is
    /// meaningful; the magnitude and step are the platform's
    /// (Windows `GetClipboardSequenceNumber`, macOS
    /// `NSPasteboard.changeCount`). The TYPE TEXT dance
    /// baselines it beside its snapshot and re-baselines after
    /// its own clear/write, so a later difference is positive
    /// evidence of a copy the text channel alone cannot see.
    ///
    /// `None` = no counter on this backend (Linux outside a
    /// real X11 session: the Wayland portal exposes no
    /// counter, and under XWayland a native copy and a
    /// compositor-side persist takeover both arrive as
    /// bridge-window assertions; a polled X11 owner id or
    /// `TIMESTAMP` target cannot separate a manager takeover
    /// of unchanged contents from a copy either, so the X11
    /// counter is an XFixes assertion stream with manager
    /// takeovers suppressed by identity) or the counter could
    /// not be read.
    /// `None` on either side of a comparison is no evidence of
    /// a change, never evidence of one, so counter-less
    /// backends keep the text-only checks exactly.
    fn clipboard_change_counter(&self) -> Option<u64> {
        None
    }
    /// Whether the clipboard currently holds non-text content
    /// (an image, rich text, a file list, …) beside or instead
    /// of its text channel. Only consulted when the all-formats
    /// snapshot is unsupported (Linux/macOS text-only snapshot):
    /// `Some(true)` lets the TYPE TEXT dance warn that the
    /// text-only restore will not bring those formats back,
    /// instead of silently replacing an image clipboard with
    /// the restored empty/text state. `Some(false)` = positively
    /// text-only/empty; `None` = this backend cannot tell (or
    /// the query failed), which keeps the quiet text fallback —
    /// no evidence, never a guessed warning. Backends with a
    /// faithful all-formats snapshot need not implement it.
    fn clipboard_has_non_text_content(&self) -> Option<bool> {
        None
    }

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
    /// Playback variant of [`window_exists`](Self::window_exists)
    /// for IF WINDOW EXISTS / WAIT FOR WINDOW: identical matching,
    /// but a backtracking pattern that exhausts its step budget
    /// queues the warn-once GUI warning
    /// ([`queue_backend_warning`](Self::queue_backend_warning))
    /// instead of the deduplicated stderr line the edit-dialog
    /// Test path keeps (a queued dialog would stack on the edit
    /// dialog there, while stderr is invisible to a GUI playback
    /// user — and WAIT polls, so per-poll logging would spam).
    /// The default delegates to the plain variant — headless hosts
    /// keep the stderr line; GUI backends override.
    fn window_exists_for_playback(&self, title: &str, treat_as_regex: bool) -> bool {
        self.window_exists(title, treat_as_regex)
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
    /// Playback window query/op forms with the stop flag — see
    /// [`open_url_checked_stoppable`](Self::open_url_checked_stoppable).
    /// Enumeration (and, on some backends, the activate/raise legs
    /// before the op itself) can block long enough for a stop to
    /// land mid-command: backends override these to re-check
    /// `is_stopped` after enumerating and between legs, so the
    /// close/switch/move never fires after the abort and no
    /// backend warning (unavailable session, refused op, regex
    /// step-limit) queues for it — a queued warning would dialog
    /// the user for a command they just aborted and burn its
    /// one-time dedup slot. The defaults keep the plain forms for
    /// hosts whose query/op cannot be split, with the entry gate:
    /// a stop already set queries/operates on nothing.
    fn window_exists_for_playback_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        !is_stopped() && self.window_exists_for_playback(title, treat_as_regex)
    }
    fn close_window_by_title_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if !is_stopped() {
            self.close_window_by_title(title, treat_as_regex);
        }
    }
    fn switch_to_window_by_title_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if !is_stopped() {
            self.switch_to_window_by_title(title, treat_as_regex);
        }
    }
    fn set_window_rect_by_title_stoppable(
        &self,
        title: &str,
        treat_as_regex: bool,
        state: i32,
        rect: Option<Rect>,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if !is_stopped() {
            self.set_window_rect_by_title(title, treat_as_regex, state, rect);
        }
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
    /// does NOT throw at this layer: .NET's full-scan fallback matches
    /// every process (wave-39 BB-fix) — the IF PROCESS EXISTS command
    /// guards blank names before reaching here, so that match-all
    /// never gates a macro body. The default wraps `process_exists` in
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
    /// Playback variant of
    /// [`process_exists_checked_for_playback`](Self::process_exists_checked_for_playback)
    /// with the stop flag, for IF PROCESS EXISTS: a stop
    /// landing during the process enumeration or the candidate
    /// scan abandons it instead of enumerating (and matching
    /// against) the whole process list first — on a huge
    /// process list the stop hotkey otherwise appeared dead
    /// until the scan finished. Abandoning returns
    /// `Some(false)` with no verdict and no warning: the
    /// command re-checks the stop flag before reporting an
    /// error or applying the branch jump, so neither happens.
    /// Backends override to poll `is_stopped` through the
    /// enumeration and matching and to gate the warn-once
    /// warning on it; the default keeps the plain form with
    /// the entry gate: a stop already set enumerates nothing.
    /// The edit dialog's Test button keeps the unstoppable
    /// checked form.
    fn process_exists_checked_for_playback_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Option<bool> {
        if is_stopped() {
            return Some(false);
        }
        self.process_exists_checked_for_playback(name, treat_as_regex)
    }
    /// Playback process query with the stop flag — see
    /// [`window_exists_for_playback_stoppable`](Self::window_exists_for_playback_stoppable).
    /// WAIT FOR PROCESS polls this: enumeration can block long
    /// enough for a stop to land mid-poll, and the GUI backends'
    /// warn-once regex warning (unevaluatable pattern / step-limit
    /// abort) must not queue for the aborted wait or burn its
    /// one-time dedup slot. Backends override to poll
    /// `is_stopped` through the enumeration and matching (a stop
    /// mid-poll abandons it with `false` and no verdict, warning
    /// or enumeration-failure panic) and to gate the warning
    /// sink on it; the default keeps the plain form with
    /// the entry gate: a stop already set enumerates nothing.
    fn process_exists_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        !is_stopped() && self.process_exists(name, treat_as_regex)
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
    /// Playback `OPEN WEBSITE` with the stop flag: backends whose
    /// launcher wait can block for seconds (Linux `xdg-open`, macOS
    /// `open`) poll `is_stopped` while waiting and abandon the wait
    /// promptly on stop — the already-spawned launcher is left
    /// alone, like at the wait deadline — instead of holding the
    /// playback worker (and the strip's finish) for the whole
    /// bound. A stop already set at entry launches nothing and
    /// reports `Ok`. The default keeps the plain checked launch
    /// for hosts whose launch cannot be polled (Windows
    /// `ShellExecuteW`, modal elevation prompts).
    fn open_url_checked_stoppable(
        &self,
        url: &str,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        // The launch itself cannot be polled on these hosts, but
        // the entry gate still applies, like the shutdown/lock
        // defaults below: a stop that landed after the command's
        // boundary check must not launch anything.
        if is_stopped() {
            return Ok(());
        }
        self.open_url_checked(url)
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
    /// Playback `OPEN FILE` with the stop flag — see
    /// [`open_url_checked_stoppable`](Self::open_url_checked_stoppable).
    /// Unchecked like `open_file`: failures are logged/queued by
    /// the backend, never reported to the command. A stop set at
    /// entry (or landing during association resolution) launches
    /// nothing.
    fn open_file_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        // Entry gate, like `open_url_checked_stoppable`: a stop
        // already set launches nothing even on hosts whose launch
        // cannot be polled.
        if !is_stopped() {
            self.open_file(path, arguments, run_as_admin);
        }
    }
    /// Checked form of [`open_file_stoppable`](Self::open_file_stoppable)
    /// for backends that implement the unchecked form on top of the
    /// checked one.
    fn open_file_checked_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        // Entry gate, like `open_url_checked_stoppable`.
        if is_stopped() {
            return Ok(());
        }
        self.open_file_checked(path, arguments, run_as_admin)
    }
    /// 1=shutdown 2=reboot 0=logout (specified ShutdownSystem codes).
    fn shutdown_system(&self, _code: i32) {}
    fn lock_workstation(&self) {}
    /// Playback `SHUTDOWN` with the stop flag — see
    /// [`open_url_checked_stoppable`](Self::open_url_checked_stoppable).
    /// A stop already set at entry fires nothing: the boundary race
    /// must not power the machine off after the user aborted.
    /// Backends whose shutdown request waits on a helper process
    /// (Linux `systemctl`, macOS `osascript`) abandon that wait
    /// promptly on stop; the request already issued is left to the
    /// OS, exactly as at the wait deadline. The default keeps the
    /// plain call for hosts whose request cannot be polled
    /// (Windows `ExitWindowsEx` returns at once).
    fn shutdown_system_stoppable(&self, code: i32, is_stopped: &dyn Fn() -> bool) {
        if !is_stopped() {
            self.shutdown_system(code);
        }
    }
    /// Playback `SHUTDOWN` (Lock) with the stop flag — see
    /// [`shutdown_system_stoppable`](Self::shutdown_system_stoppable).
    fn lock_workstation_stoppable(&self, is_stopped: &dyn Fn() -> bool) {
        if !is_stopped() {
            self.lock_workstation();
        }
    }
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
    /// `block=true` returns whether input is now blocked.
    /// `block=false` returns whether input is now confirmed
    /// unblocked — including when this host never blocked it, so
    /// a backend with no blocking mechanism reports `true` for
    /// the release and `false` only for the block. A `false`
    /// release therefore means a block this host took may still
    /// be in effect; playback retains it and retries the release
    /// on its cleanup passes instead of forgetting it. The
    /// default never blocks, so its release is a confirmed
    /// no-op.
    fn block_input(&self, block: bool) -> bool {
        !block
    }
    /// Tick count of the last input event WE injected (playback). Used by the
    /// pause-on-mouse poller to ignore self-inflicted cursor moves.
    fn last_injected_input_ms(&self) -> i64 {
        0
    }
    /// Connect a dial-up/VPN entry by name (RASConnect command).
    fn connect_vpn(&self, _name: &str) {}
    /// Playback `DIAL-UP/VPN` with the stop flag — see
    /// [`shutdown_system_stoppable`](Self::shutdown_system_stoppable).
    /// Activation waits run to ~65 s on Linux/macOS; a stop during
    /// the wait abandons it promptly and silently (no playback
    /// error for an abort the user asked for), leaving the dial
    /// already issued to the OS — abandoning the wait does not
    /// cancel an activation the system has accepted, and killing
    /// the helper client would not either. The default keeps the
    /// plain call for hosts whose dial cannot be polled (the
    /// Windows dial dialog is modal and carries its own cancel).
    fn connect_vpn_stoppable(&self, name: &str, is_stopped: &dyn Fn() -> bool) {
        if !is_stopped() {
            self.connect_vpn(name);
        }
    }
    /// Drain one-time backend degradation warnings (e.g. a Wayland
    /// portal consent denial that turned input/capture/hotkeys
    /// into no-ops). The GUI polls this on its tick and surfaces
    /// each warning once (dialog + status); headless callers may
    /// ignore it — backends also log to stderr. Default: none.
    fn take_backend_warnings(&self) -> Vec<String> {
        Vec::new()
    }
    /// Queue a backend degradation warning for the GUI
    /// (drained by [`take_backend_warnings`](Self::take_backend_warnings)),
    /// deduplicated by kind + subject for the host's lifetime, and
    /// log it to stderr. Engine code that discovers a host
    /// capability is missing mid-playback (e.g. input blocking
    /// refused) reports through here instead of discarding the
    /// failure: stderr alone is invisible to GUI users, who would
    /// otherwise believe the feature worked. The default only
    /// logs — headless hosts, whose user is at a terminal; the GUI
    /// backends override to also queue for the dialog/status
    /// surface. Callers may report the same degradation on every
    /// occurrence (a WAIT command in a loop, a repeated failed
    /// launch), so every surface deduplicates through
    /// [`WarningGate`]: the exact same warning (same `key`, same
    /// message up to whitespace) shows once however often it
    /// recurs, while the same kind naming a different subject —
    /// another file that failed to open, another unmapped key,
    /// shutdown instead of restart — gets its own warning instead
    /// of being suppressed by the first. Dialogs are capped per
    /// kind and in total (see [`WarningGate`]); past the cap the
    /// warning is log-only after one summary. `key` is usually a
    /// static degradation kind, but may carry a bounded dynamic
    /// part (e.g. the unmatchable regex pattern, whose message
    /// does not name it) so distinct causes each warn once;
    /// callers must not mint keys unboundedly, and must not echo
    /// sensitive content (e.g. clipboard text) into `key` or
    /// `msg` — both reach the dialog and the log.
    ///
    /// `msg` may embed untrusted text (a path, a window title,
    /// an OS error string), so every surface renders it through
    /// [`bounded_warning_line`] — verbatim, a newline/control/
    /// bidi/zero-width char in the subject could forge extra
    /// log/dialog lines or visually reorder its own message,
    /// and an extreme-length subject would hand the log or
    /// dialog an unbounded body. Deduplication still keys on
    /// the raw `key` + `msg` (see [`WarningGate`]), so two
    /// subjects that merely render alike past the elision
    /// still warn separately.
    fn queue_backend_warning(&self, key: &str, msg: String) {
        // Headless analogue of the GUI backends' per-host gate:
        // with no per-host state to key on, claim per process.
        // Capped warnings still log (the terminal is the only
        // surface here); exact repeats stay silent.
        match process_warning_gate()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .claim(key, &msg)
        {
            WarningClaim::Show { occurrence } => {
                crate::err_line!("openrecorder: warning: {}", warning_line(&msg, occurrence))
            }
            WarningClaim::Duplicate => {}
            WarningClaim::Capped {
                summary,
                occurrence,
            } => {
                crate::err_line!("openrecorder: warning: {}", warning_line(&msg, occurrence));
                if let Some(summary) = summary {
                    crate::err_line!("openrecorder: warning: {summary}");
                }
            }
        }
    }
    /// Re-arm one warning identity queued through
    /// [`queue_backend_warning`](Self::queue_backend_warning):
    /// the degradation recovered, so its next recurrence warns
    /// again (as a distinct occurrence line, within the usual
    /// dialog caps) instead of staying silent for the host's
    /// lifetime. Callers pass the exact `key` + `msg` they
    /// queue; forgetting an unclaimed identity is a no-op. The
    /// default re-arms the process-wide headless gate; the GUI
    /// backends override to re-arm their per-host gate.
    fn forget_backend_warning(&self, key: &str, msg: &str) {
        process_warning_gate()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(key, msg);
    }
    /// Re-arm every warning identity queued under `key`,
    /// whatever message each carried: for degradations whose
    /// message embeds a dynamic part (an OS error string, a
    /// fallback count) the recovering caller cannot reproduce
    /// the exact `key` + `msg` pair
    /// [`forget_backend_warning`](Self::forget_backend_warning)
    /// needs, but the key alone names the degradation that
    /// recovered. Same caps rule: dialog counts are not
    /// refunded. The default re-arms the process-wide headless
    /// gate; the GUI backends override to re-arm their per-host
    /// gate.
    fn forget_backend_warning_key(&self, key: &str) {
        process_warning_gate()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget_key(key);
    }
}

/// The process-wide gate behind the default (headless)
/// [`PlatformHost::queue_backend_warning`], shared with its
/// [`PlatformHost::forget_backend_warning`] so a re-arm lands
/// in the same gate the warning claimed.
fn process_warning_gate() -> &'static std::sync::Mutex<WarningGate> {
    static GATE: std::sync::LazyLock<std::sync::Mutex<WarningGate>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(WarningGate::default()));
    &GATE
}

/// Most dialogs one warning kind may queue per gate lifetime.
/// Five distinct subjects (files, keys, patterns) show the
/// pattern; a macro failing on hundreds must not queue hundreds
/// of dialogs.
pub(crate) const MAX_WARNING_DIALOGS_PER_KIND: usize = 5;
/// Most warning dialogs (including summaries) one gate queues in
/// its lifetime, across all kinds. The last slot is reserved for
/// a summary so hitting the cap is itself reported once.
pub(crate) const MAX_WARNING_DIALOGS_TOTAL: usize = 25;
/// Most distinct warnings a gate tracks for deduplication. Past
/// this, new warnings are log-only (with the usual one summary)
/// rather than growing the set without bound on endless distinct
/// subjects; repeats of untracked warnings log each time.
const MAX_TRACKED_WARNINGS: usize = 512;
/// The one summary queued when a kind (or the total) hits its
/// dialog cap: later warnings of that kind are log-only.
pub(crate) const WARNING_DIALOG_LIMIT_SUMMARY: &str = "More warnings like the previous \
    ones occurred; further warnings will be written to the log only instead of \
    shown as dialogs.";
/// Most chars one rendered warning line may carry (see
/// [`bounded_warning_line`]). Matches the UI notice-line cap.
pub(crate) const MAX_WARNING_LINE_CHARS: usize = crate::display_text::MAX_DISPLAY_LINE_CHARS;

/// Render a warning message as one bounded escaped line for the
/// stderr log and the GUI queue — the engine-side counterpart
/// of the UI's bounded notice line, sharing its rendering
/// ([`crate::display_text`]) so the invisible-character set
/// cannot drift between surfaces. A warning can embed
/// untrusted text (a path, a window title, an OS error
/// string): verbatim, a newline could forge extra log/dialog
/// lines, a control/escape sequence could drive the terminal,
/// a bidi override could visually reorder the message, an
/// invisible or blank-placeholder char could hide inside it or
/// impersonate a space, and an extreme-length subject would
/// hand either surface an unbounded body. Every such char
/// renders escaped (joiners included, so subjects differing
/// only by one stay distinct), script-context spelling (a flag
/// tag sequence, braille/Hangul blanks beside their script, a
/// variation selector after a base) renders as written, and an
/// over-long line is elided in the middle to at most
/// [`MAX_WARNING_LINE_CHARS`] chars. Ordinary short text renders
/// exactly as before. Display only: deduplication keys on the
/// raw message, not this line.
pub(crate) fn bounded_warning_line(msg: &str) -> String {
    crate::display_text::bounded_display_line(
        msg,
        crate::display_text::BoundedLineMode::EscapeInvisible,
    )
}

/// Outcome of claiming one warning in a [`WarningGate`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WarningClaim {
    /// This kind+subject, within the dialog caps: log it and
    /// queue the dialog. `occurrence` counts claims of this
    /// identity over the gate's lifetime (1 = first; a claim
    /// after a [`WarningGate::forget`] re-arm is 2, 3, ...), so
    /// the rendered line can name the repeat — an identical
    /// line would be swallowed by the GUI's seen-warning set
    /// even though the gate re-queued it.
    Show { occurrence: usize },
    /// Exact repeat of an already-claimed warning: stay silent.
    Duplicate,
    /// A distinct warning past a dialog cap: log it, queue no
    /// dialog for it, and queue `summary` instead when present
    /// (once per kind, within the total cap). `occurrence` is
    /// as in `Show` (0 = untracked past the tracking cap, so
    /// no count is known).
    Capped {
        summary: Option<&'static str>,
        occurrence: usize,
    },
}

/// Render one claimed warning for the log/GUI queue: the
/// bounded escaped line, naming the occurrence from the
/// second claim of a re-armed identity on so a recurrence
/// reads as new information (and is not deduped away as the
/// identical line the GUI already showed).
pub(crate) fn warning_line(msg: &str, occurrence: usize) -> String {
    if occurrence >= 2 {
        bounded_warning_line(&format!("{msg} (occurrence {occurrence} in this session)"))
    } else {
        bounded_warning_line(msg)
    }
}

/// Deduplication + dialog cap behind every backend-warning
/// surface (GUI queue and headless stderr alike), so the two
/// keep equivalent semantics.
///
/// Identity is kind + subject: the caller's `key` (which may
/// itself carry the subject, e.g. a regex pattern) plus the
/// message with whitespace runs collapsed, so the same failure
/// naming a different file/key/action warns separately while an
/// exact repeat in a playback loop warns once. Only a hash pair
/// of the identity is retained — subject text (paths, patterns)
/// is not kept in the set. The kind used for the per-kind cap is
/// the key up to its first `:` (dynamic subjects follow it), or
/// the whole key when it has none.
///
/// A poisoned lock still claims correctly at the call sites —
/// a panicked warner must not turn every later warning into a
/// repeat.
#[derive(Default)]
pub(crate) struct WarningGate {
    /// Claimed identities, each mapped to its key's hash pair
    /// so [`forget_key`](Self::forget_key) can re-arm every
    /// message variant of one degradation without retaining
    /// the key text.
    seen: std::collections::HashMap<(u64, u64), (u64, u64)>,
    /// Claims per identity over the gate's lifetime, retained
    /// across [`forget`](Self::forget) so a re-armed recurrence
    /// knows its occurrence number. Bounded to
    /// [`MAX_TRACKED_WARNINGS`] like `seen` — but retention
    /// across a re-arm means the cap needs its own enforcement:
    /// a kind that keeps recovering and failing on a new
    /// subject each time would otherwise add one entry per
    /// subject forever while `seen` stays small. Past the cap,
    /// counting a new identity evicts a forgotten identity's
    /// count (one no longer in `seen`); that identity's next
    /// recurrence then renders as a first claim again, the
    /// bounded-memory trade the tracking cap already makes.
    occurrences: std::collections::HashMap<(u64, u64), usize>,
    /// Per-kind dialog counts, keyed by the kind's hash pair
    /// like `seen` — a key with no `:` makes the whole
    /// (potentially extreme-length) key the kind, and retaining
    /// it verbatim would keep unbounded caller text in the gate
    /// for its lifetime.
    shown_per_kind: std::collections::HashMap<(u64, u64), usize>,
    shown_total: usize,
    summarized_kinds: std::collections::HashSet<(u64, u64)>,
}

impl WarningGate {
    pub(crate) fn claim(&mut self, key: &str, msg: &str) -> WarningClaim {
        let identity = warning_identity(key, msg);
        if self.seen.contains_key(&identity) {
            return WarningClaim::Duplicate;
        }
        let tracked = self.seen.len() < MAX_TRACKED_WARNINGS;
        let occurrence = if tracked {
            self.seen.insert(identity, warning_identity(key, ""));
            // Keep the counts bounded (see the field doc): a
            // new identity past the cap evicts a forgotten
            // identity's count. A victim always exists here —
            // `seen` held fewer than the cap before this
            // insert, so a full `occurrences` cannot consist
            // solely of identities still in `seen` — but if
            // none is found the claim goes uncounted (0)
            // rather than growing the map or panicking in
            // the warning tail.
            let counted = self.occurrences.contains_key(&identity)
                || self.occurrences.len() < MAX_TRACKED_WARNINGS
                || self
                    .occurrences
                    .keys()
                    .find(|id| !self.seen.contains_key(id))
                    .copied()
                    .is_some_and(|victim| self.occurrences.remove(&victim).is_some());
            if counted {
                let count = self.occurrences.entry(identity).or_insert(0);
                *count = count.saturating_add(1);
                *count
            } else {
                0
            }
        } else {
            0
        };
        let kind = match key.split(':').next() {
            Some(kind) if !kind.is_empty() => kind,
            _ => key,
        };
        let kind = warning_identity(kind, "");
        let shown_for_kind = self.shown_per_kind.get(&kind).copied().unwrap_or(0);
        // Reserve the final total slot for a summary.
        if tracked
            && shown_for_kind < MAX_WARNING_DIALOGS_PER_KIND
            && self.shown_total + 1 < MAX_WARNING_DIALOGS_TOTAL
        {
            *self.shown_per_kind.entry(kind).or_insert(0) += 1;
            self.shown_total += 1;
            return WarningClaim::Show { occurrence };
        }
        let summary =
            if self.shown_total < MAX_WARNING_DIALOGS_TOTAL && self.summarized_kinds.insert(kind) {
                self.shown_total += 1;
                Some(WARNING_DIALOG_LIMIT_SUMMARY)
            } else {
                None
            };
        WarningClaim::Capped {
            summary,
            occurrence,
        }
    }

    /// Re-arm one warning identity: the next claim of the same
    /// kind+subject is judged afresh instead of `Duplicate`.
    /// For a degradation that recovered and then recurred — the
    /// recurrence is new information, not a repeat of a state
    /// the user already knows about. Dialog counts are NOT
    /// refunded, so the per-kind and total caps still bound how
    /// many dialogs a flapping degradation can queue; past the
    /// cap each recurrence is log-only (with the usual one
    /// summary). Forgetting an unclaimed identity is a no-op.
    /// (The Linux block-input re-grab and the clipboard
    /// dance's successful restore re-arm this way; clipboard
    /// operations that recover re-arm by key, see
    /// [`forget_key`](Self::forget_key).)
    pub(crate) fn forget(&mut self, key: &str, msg: &str) {
        self.seen.remove(&warning_identity(key, msg));
    }

    /// Re-arm every claimed identity under `key`, whatever
    /// message it carried — [`forget`](Self::forget) for a
    /// degradation whose message embeds a dynamic part (an OS
    /// error string, a fallback count) the recovering caller
    /// cannot reproduce exactly. Dialog counts are NOT
    /// refunded, like `forget`; other keys stay latched.
    pub(crate) fn forget_key(&mut self, key: &str) {
        let key_identity = warning_identity(key, "");
        self.seen
            .retain(|_, claimed_key| *claimed_key != key_identity);
    }
}

/// Hash pair of a warning's kind+subject identity: the key
/// verbatim, then the message with whitespace runs collapsed to
/// one space and the ends trimmed (the same failure reworded
/// only in spacing is the same warning; paths and patterns stay
/// case-sensitive). Two independent FNV-1/FNV-1a passes keep a
/// collision from silently suppressing a distinct warning, and
/// hashing keeps subject text out of the retained set.
pub(crate) fn warning_identity(key: &str, msg: &str) -> (u64, u64) {
    fn feed(state: &mut (u64, u64), byte: u8) {
        state.0 = (state.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        state.1 = state.1.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(byte);
    }
    let mut state = (0xcbf2_9ce4_8422_2325_u64, 0x8422_2325_cbf2_9ce4_u64);
    for &byte in key.as_bytes() {
        feed(&mut state, byte);
    }
    feed(&mut state, 0);
    let mut pending_space = false;
    let mut wrote_any = false;
    for ch in msg.chars() {
        if ch.is_whitespace() {
            pending_space = wrote_any;
            continue;
        }
        if pending_space {
            feed(&mut state, b' ');
            pending_space = false;
        }
        let mut buf = [0_u8; 4];
        for &byte in ch.encode_utf8(&mut buf).as_bytes() {
            feed(&mut state, byte);
        }
        wrote_any = true;
    }
    state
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
    /// The wait is about to claim its resume chord: a host that
    /// owns other hotkeys on the same chord (the launcher's
    /// entry/ghost chords) yields them here so the wait can
    /// register, and restores them from
    /// `resume_play_wait_for_user`. Default: nothing to yield.
    fn suspend_hotkeys_for_wait_user(&mut self, _resume_chord: Option<(i32, HotkeyModifiers)>) {}
    /// Arm WAIT FOR USER's own chords — the resume chord (sets
    /// `return_flow`) and the abort chord (sets `abort_macro` and
    /// `return_flow`) — returning `(resume_armed, abort_armed)`.
    /// A `None` chord is not attempted and reports `false`. The
    /// engine's `PlaybackProxy` overrides this to track the pair
    /// so a modal-dialog suspend drops them with every other OS
    /// chord (pressing the chord a capture dialog is reading must
    /// not end/abort the wait from behind it) and the last resume
    /// re-arms them for the still-live wait; a wait that starts
    /// under a suspend parks its chords and reports them armed so
    /// the wait itself is not skipped. Hosts without an engine
    /// (direct command execution) register raw, exactly as the
    /// command did before.
    fn register_wait_user_chords(
        &mut self,
        platform: &dyn PlatformHost,
        resume: Option<(i32, HotkeyModifiers)>,
        abort: Option<(i32, HotkeyModifiers)>,
        return_flow: &Arc<AtomicBool>,
        abort_macro: &Arc<AtomicBool>,
    ) -> (bool, bool) {
        let resume_armed = resume.is_some_and(|(vk, mods)| {
            let flag = Arc::clone(return_flow);
            platform.try_register_hotkey(
                vk,
                mods,
                Box::new(move || flag.store(true, Ordering::SeqCst)),
            )
        });
        let abort_armed = abort.is_some_and(|(vk, mods)| {
            let abort_flag = Arc::clone(abort_macro);
            let resume_flag = Arc::clone(return_flow);
            platform.try_register_hotkey(
                vk,
                mods,
                Box::new(move || {
                    abort_flag.store(true, Ordering::SeqCst);
                    resume_flag.store(true, Ordering::SeqCst);
                }),
            )
        });
        (resume_armed, abort_armed)
    }
    /// Arm WAIT FOR USER's any-input watch (sets `return_flow` on
    /// the first user input). The engine's `PlaybackProxy` gates
    /// the callback while a modal suspend is up, so typing or
    /// clicking into the dialog does not end the wait; hosts
    /// without an engine watch raw.
    fn watch_wait_user_input(
        &mut self,
        platform: &dyn PlatformHost,
        return_flow: &Arc<AtomicBool>,
    ) -> Option<Box<dyn InputWatch>> {
        let flag = Arc::clone(return_flow);
        platform.watch_any_input(Box::new(move || flag.store(true, Ordering::SeqCst)))
    }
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
    /// Record a key event a command just injected (KEYBOARD), so
    /// the playback engine can release keys still held when
    /// playback stops/finishes between a KeyDown and its KeyUp
    /// (abort mid-press). Default: not tracked (direct command
    /// execution outside the engine).
    fn note_injected_key(&mut self, _vk: i32, _event: KeyboardEventType) {}
    /// Like [`note_injected_key`](Self::note_injected_key), but for
    /// the paste chord's own modifier/'V': tracked so the stop
    /// cleanup can release a chord key whose KeyUp never landed,
    /// yet not macro-held state. A stuck chord key must not be
    /// read back as a key the macro is holding — the next paste
    /// would suspend it as macro state (warning that a held 'V'
    /// was lost, or leaving a stuck paste modifier down as if
    /// the macro owned it) instead of simply pressing and
    /// releasing it again.
    ///
    /// Default: not tracked. A host that tracks held keys only
    /// through [`note_injected_key`](Self::note_injected_key) /
    /// [`held_injected_keys`](Self::held_injected_keys) has a
    /// single registry with no origin split, so noting chord
    /// keys into it would make a stuck chord key
    /// indistinguishable from a macro-held one — exactly the
    /// misread above. Leaving chord keys untracked keeps that
    /// registry macro-only (the next paste presses and releases
    /// a stuck chord key as its own, unsticking it); the cost is
    /// that such a host cannot drain a stuck chord key from
    /// `held_injected_keys` on stop. A host that wants that
    /// cleanup tracking must override this to record chord keys
    /// separately from macro keys and override
    /// [`macro_held_injected_keys`](Self::macro_held_injected_keys)
    /// to exclude them, as the engine's playback proxy does.
    fn note_chord_key(&mut self, _vk: i32, _event: KeyboardEventType) {}
    /// VKs currently held down (a noted KeyDown with no matching
    /// KeyUp yet), in press order. Chord keys are included only
    /// when the host tracks them (see
    /// [`note_chord_key`](Self::note_chord_key)).
    /// Default: nothing tracked (direct command execution outside
    /// the engine, where no held state exists).
    fn held_injected_keys(&self) -> Vec<i32> {
        Vec::new()
    }
    /// VKs the macro itself holds down, excluding the paste
    /// chord's own keys (see
    /// [`note_chord_key`](Self::note_chord_key)). The paste chord
    /// reads this so a macro-held modifier neither turns Ctrl+V
    /// into a different chord nor gets released out from under
    /// the macro. Default: every held key — correct for hosts
    /// using the default `note_chord_key`, whose registry holds
    /// macro keys only; a host that tracks chord keys must
    /// override this to exclude them.
    fn macro_held_injected_keys(&self) -> Vec<i32> {
        self.held_injected_keys()
    }
    /// Mouse counterpart of [`note_injected_key`](Self::note_injected_key):
    /// a stop/finish mid-drag must not leave the button held.
    fn note_injected_mouse_button(&mut self, _code: MouseEventCodes) {}
}

#[cfg(test)]
mod tests {
    use super::{
        bounded_warning_line, warning_identity, warning_line, PlatformHost, WarningClaim,
        WarningGate, MAX_TRACKED_WARNINGS, MAX_WARNING_DIALOGS_PER_KIND, MAX_WARNING_DIALOGS_TOTAL,
        MAX_WARNING_LINE_CHARS, WARNING_DIALOG_LIMIT_SUMMARY,
    };

    #[test]
    fn warning_gate_claims_each_subject_once_per_kind() {
        // The warn-once contract behind every backend-warning
        // surface: first claim shows, exact repeats (a WAIT
        // command in a loop, a repeated failed launch) stay
        // silent, a different subject of the same kind still gets
        // its own warning, and so does a different kind.
        let mut gate = WarningGate::default();
        assert_eq!(
            gate.claim("open-file-failed", "could not open /tmp/a.txt: missing"),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(
            gate.claim("open-file-failed", "could not open /tmp/a.txt: missing"),
            WarningClaim::Duplicate
        );
        // Whitespace-only rewording is the same warning.
        assert_eq!(
            gate.claim(
                "open-file-failed",
                "  could not open   /tmp/a.txt: missing\n"
            ),
            WarningClaim::Duplicate
        );
        assert_eq!(
            gate.claim("open-file-failed", "could not open /tmp/b.txt: missing"),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(
            gate.claim("lock-failed", "could not open /tmp/b.txt: missing"),
            WarningClaim::Show { occurrence: 1 }
        );
        // A subject carried in the key (regex pattern) separates
        // warnings whose messages are identical.
        assert_eq!(
            gate.claim("unmatchable-window-regex:([", "bad pattern"),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(
            gate.claim("unmatchable-window-regex:([", "bad pattern"),
            WarningClaim::Duplicate
        );
        assert_eq!(
            gate.claim("unmatchable-window-regex:)*", "bad pattern"),
            WarningClaim::Show { occurrence: 1 }
        );
    }

    #[test]
    fn warning_gate_forget_rearms_without_refunding_caps() {
        // A degradation that recovered and recurred warns again
        // after `forget`, but the dialog counts are not
        // refunded: re-arming the same identity repeatedly still
        // hits the per-kind cap instead of dialoguing forever.
        let mut gate = WarningGate::default();
        // Forgetting an unclaimed identity is a no-op.
        gate.forget("reblock-failed", "could not re-block");
        for occurrence in 1..=MAX_WARNING_DIALOGS_PER_KIND {
            // Each re-armed recurrence claims afresh and knows
            // its occurrence number, so its rendered line is
            // distinct from the ones already shown.
            assert_eq!(
                gate.claim("reblock-failed", "could not re-block"),
                WarningClaim::Show { occurrence }
            );
            // Without a forget in between it stays a duplicate.
            assert_eq!(
                gate.claim("reblock-failed", "could not re-block"),
                WarningClaim::Duplicate
            );
            gate.forget("reblock-failed", "could not re-block");
        }
        assert_eq!(
            gate.claim("reblock-failed", "could not re-block"),
            WarningClaim::Capped {
                summary: Some(WARNING_DIALOG_LIMIT_SUMMARY),
                occurrence: MAX_WARNING_DIALOGS_PER_KIND + 1,
            }
        );
        // The rendered repeat names its occurrence; the first
        // claim renders exactly as before.
        assert_eq!(warning_line("could not re-block", 1), "could not re-block");
        assert_eq!(
            warning_line("could not re-block", 2),
            "could not re-block (occurrence 2 in this session)"
        );
        // A different identity is untouched by the forget.
        assert_eq!(
            gate.claim("other-kind", "could not re-block"),
            WarningClaim::Show { occurrence: 1 }
        );
    }

    #[test]
    fn warning_gate_forget_key_rearms_every_message_variant() {
        // A degradation whose message embeds a dynamic part (an
        // OS error string) cannot be re-armed by exact
        // key+message when it recovers: `forget_key` re-arms
        // every variant under the key, leaves other keys
        // latched, and does not refund the dialog caps (the
        // occurrence count keeps rising).
        let mut gate = WarningGate::default();
        assert_eq!(
            gate.claim("clipboard-set-failed", "set failed (gone)"),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(
            gate.claim("clipboard-set-failed", "set failed (busy)"),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(
            gate.claim("clipboard-clear-failed", "clear failed (gone)"),
            WarningClaim::Show { occurrence: 1 }
        );
        gate.forget_key("clipboard-set-failed");
        assert_eq!(
            gate.claim("clipboard-set-failed", "set failed (gone)"),
            WarningClaim::Show { occurrence: 2 }
        );
        assert_eq!(
            gate.claim("clipboard-set-failed", "set failed (busy)"),
            WarningClaim::Show { occurrence: 2 }
        );
        assert_eq!(
            gate.claim("clipboard-clear-failed", "clear failed (gone)"),
            WarningClaim::Duplicate
        );
        // Forgetting an unclaimed key is a no-op.
        gate.forget_key("never-claimed");
    }

    #[test]
    fn warning_gate_caps_dialogs_per_kind_with_one_summary() {
        let mut gate = WarningGate::default();
        for i in 0..MAX_WARNING_DIALOGS_PER_KIND {
            assert_eq!(
                gate.claim("open-file-failed", &format!("could not open /tmp/{i}.txt")),
                WarningClaim::Show { occurrence: 1 },
                "subject {i}"
            );
        }
        // Past the per-kind cap: log-only, one summary, then
        // repeats of a capped subject stay silent (tracked) and
        // further distinct subjects get no second summary.
        assert_eq!(
            gate.claim("open-file-failed", "could not open /tmp/more.txt"),
            WarningClaim::Capped {
                summary: Some(WARNING_DIALOG_LIMIT_SUMMARY),
                occurrence: 1,
            }
        );
        assert_eq!(
            gate.claim("open-file-failed", "could not open /tmp/more.txt"),
            WarningClaim::Duplicate
        );
        assert_eq!(
            gate.claim("open-file-failed", "could not open /tmp/even-more.txt"),
            WarningClaim::Capped {
                summary: None,
                occurrence: 1,
            }
        );
        // Another kind is unaffected by this kind's cap.
        assert_eq!(
            gate.claim("lock-failed", "workstation is NOT locked"),
            WarningClaim::Show { occurrence: 1 }
        );
    }

    #[test]
    fn warning_gate_caps_dialogs_in_total_with_summary() {
        // Many kinds, each under its per-kind cap, still cannot
        // queue dialogs without bound: the total cap holds and
        // its last slot carries the summary.
        let mut gate = WarningGate::default();
        let mut shown = 0;
        let mut summaries = 0;
        for kind in 0..MAX_WARNING_DIALOGS_TOTAL {
            match gate.claim(&format!("kind-{kind}"), "degraded") {
                WarningClaim::Show { .. } => shown += 1,
                WarningClaim::Capped { summary, .. } => {
                    if summary.is_some() {
                        summaries += 1;
                    }
                }
                WarningClaim::Duplicate => panic!("distinct kinds must not dedupe"),
            }
        }
        assert_eq!(shown + summaries, MAX_WARNING_DIALOGS_TOTAL);
        assert_eq!(summaries, 1);
        // Once the total is spent, even a fresh kind is log-only.
        assert_eq!(
            gate.claim("one-more-kind", "degraded"),
            WarningClaim::Capped {
                summary: None,
                occurrence: 1,
            }
        );
    }

    #[test]
    fn bounded_warning_line_keeps_ordinary_text_verbatim() {
        // Short legitimate warnings — including non-ASCII text
        // and punctuation — render exactly as before, so
        // existing log/dialog wording is unchanged.
        assert_eq!(
            bounded_warning_line("could not open /tmp/café (2).txt: missing"),
            "could not open /tmp/café (2).txt: missing"
        );
        assert_eq!(bounded_warning_line(""), "");
        let exact = "x".repeat(MAX_WARNING_LINE_CHARS);
        assert_eq!(bounded_warning_line(&exact), exact);
    }

    #[test]
    fn bounded_warning_line_escapes_forging_chars() {
        // An untrusted subject (path/title/error) must not forge
        // extra log/dialog lines, drive the terminal, reorder
        // its own message, or hide zero-width chars inside it:
        // every such char renders escaped on the one line.
        let forged = "could not open /tmp/a\nopenrecorder: warning: fake\r\t\
                      \u{1b}[31m\u{202e}b\u{200b}\u{2060}\u{2028}c.mcr: missing";
        let line = bounded_warning_line(forged);
        assert_eq!(
            line,
            "could not open /tmp/a\\nopenrecorder: warning: fake\\r\\t\
             \\u{1b}[31m\\u{202e}b\\u{200b}\\u{2060}\\u{2028}c.mcr: missing"
        );
        assert!(!line.chars().any(|c| c.is_control()));
        // Tag chars, blank placeholders outside their script,
        // stray variation selectors and the remaining
        // default-ignorables escape like the UI notice line, so
        // a warning subject carrying them cannot look empty or
        // impersonate the space-separated plain name in the log
        // or the GUI queue; script-context spelling renders as
        // written.
        assert_eq!(
            bounded_warning_line("safe\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}x"),
            "safe\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{ad}x"
        );
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(bounded_warning_line(england), england);
        assert_eq!(
            bounded_warning_line("\u{2801}\u{2800}\u{2803} \u{3131}\u{3164} \u{2764}\u{fe0f}"),
            "\u{2801}\u{2800}\u{2803} \u{3131}\u{3164} \u{2764}\u{fe0f}"
        );
    }

    #[test]
    fn bounded_warning_line_elides_extreme_length() {
        // However long the subject, the rendered line is capped
        // with head and tail surviving around an ellipsis.
        let long = format!("start{}end", "x".repeat(100_000));
        let line = bounded_warning_line(&long);
        assert_eq!(line.chars().count(), MAX_WARNING_LINE_CHARS);
        assert!(line.starts_with("start"), "{line}");
        assert!(line.ends_with("end"), "{line}");
        assert!(line.contains('\u{2026}'), "{line}");
        // Escape expansion counts toward the cap too: a subject
        // of nothing but newlines cannot expand past it.
        let escapes = bounded_warning_line(&"\n".repeat(100_000));
        // At most the cap: the head cut backs off a whole `\n`
        // escape rather than splitting one to fill it exactly.
        assert!(escapes.chars().count() <= MAX_WARNING_LINE_CHARS);
        assert!(!escapes.contains('\n'));
    }

    #[test]
    fn warning_gate_dedup_keys_on_raw_text_not_rendered_line() {
        // Two subjects differing only past the rendered line's
        // elision render identically but are distinct warnings:
        // bounding the display must not merge their identities.
        let mut gate = WarningGate::default();
        let a = format!(
            "could not open /tmp/{}a{}.txt",
            "x".repeat(500),
            "y".repeat(500)
        );
        let b = format!(
            "could not open /tmp/{}b{}.txt",
            "x".repeat(500),
            "y".repeat(500)
        );
        assert_eq!(bounded_warning_line(&a), bounded_warning_line(&b));
        assert_eq!(
            gate.claim("open-file-failed", &a),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(
            gate.claim("open-file-failed", &b),
            WarningClaim::Show { occurrence: 1 }
        );
        assert_eq!(gate.claim("open-file-failed", &a), WarningClaim::Duplicate);
    }

    #[test]
    fn warning_gate_retains_no_raw_kind_text() {
        // A key with no ':' makes the whole key the kind; even
        // an extreme-length kind is retained only as a hash
        // pair, and the per-kind cap still applies to it.
        let mut gate = WarningGate::default();
        let kind = "k".repeat(100_000);
        for i in 0..MAX_WARNING_DIALOGS_PER_KIND {
            assert_eq!(
                gate.claim(&kind, &format!("degraded {i}")),
                WarningClaim::Show { occurrence: 1 },
                "subject {i}"
            );
        }
        assert_eq!(gate.shown_per_kind.len(), 1);
        assert_eq!(
            gate.claim(&kind, "degraded more"),
            WarningClaim::Capped {
                summary: Some(WARNING_DIALOG_LIMIT_SUMMARY),
                occurrence: 1,
            }
        );
        assert_eq!(gate.summarized_kinds.len(), 1);
    }

    #[test]
    fn warning_gate_occurrence_counts_stay_bounded_across_rearms() {
        // A degradation that recovers re-arms its kind
        // (`forget_key`), so the next failure claims afresh —
        // and when each failure names a different subject (a
        // different file that failed to open, a different OS
        // error string), each claim is a new identity. The
        // occurrence counts are retained across the re-arm,
        // so without their own bound they would grow by one
        // entry per distinct subject for the host's whole
        // lifetime, past the tracking cap `seen` obeys.
        let mut gate = WarningGate::default();
        let subjects = MAX_TRACKED_WARNINGS + 100;
        for i in 0..subjects {
            gate.claim(
                "open-file-failed",
                &format!("could not open /tmp/{i}.txt: missing"),
            );
            gate.forget_key("open-file-failed");
        }
        assert!(
            gate.occurrences.len() <= MAX_TRACKED_WARNINGS,
            "occurrence counts grew to {} past the {MAX_TRACKED_WARNINGS} cap",
            gate.occurrences.len()
        );
        // The most recent subject kept its count: its
        // recurrence still names occurrence 2 instead of
        // rendering as a first claim the GUI would swallow
        // as already seen. (Dialog caps are long spent, so
        // the claim is log-only.)
        assert_eq!(
            gate.claim(
                "open-file-failed",
                &format!("could not open /tmp/{}.txt: missing", subjects - 1),
            ),
            WarningClaim::Capped {
                summary: None,
                occurrence: 2,
            }
        );
    }

    #[test]
    fn warning_gate_occurrence_count_saturates_instead_of_panicking() {
        // The count only ever rises across re-arms; at the
        // extreme it must saturate, never overflow-panic in
        // the warning tail (a warning must not turn the
        // operation it reports on into a crash).
        let mut gate = WarningGate::default();
        gate.occurrences.insert(
            warning_identity("reblock-failed", "could not re-block"),
            usize::MAX,
        );
        assert_eq!(
            gate.claim("reblock-failed", "could not re-block"),
            WarningClaim::Show {
                occurrence: usize::MAX
            }
        );
    }

    #[test]
    fn stoppable_launch_defaults_launch_nothing_when_already_stopped() {
        // Regression: the trait defaults for the stoppable launch
        // forms ignored the stop flag entirely, so a backend that
        // relies on them (its launch cannot be polled) still
        // launched when a stop landed after the command's boundary
        // check — contradicting the documented entry gate the
        // shutdown/lock defaults already honour. A stopped entry
        // launches nothing and reports `Ok`; an unstopped entry
        // launches exactly once per call.
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct RecordingHost {
            urls: AtomicUsize,
            files: AtomicUsize,
            window_ops: AtomicUsize,
            process_ops: AtomicUsize,
        }
        impl PlatformHost for RecordingHost {
            fn open_url(&self, _url: &str) {
                self.urls.fetch_add(1, Ordering::Relaxed);
            }
            fn open_file(&self, _path: &str, _arguments: &str, _run_as_admin: bool) {
                self.files.fetch_add(1, Ordering::Relaxed);
            }
            fn window_exists(&self, _title: &str, _treat_as_regex: bool) -> bool {
                self.window_ops.fetch_add(1, Ordering::Relaxed);
                true
            }
            fn close_window_by_title(&self, _title: &str, _treat_as_regex: bool) {
                self.window_ops.fetch_add(1, Ordering::Relaxed);
            }
            fn switch_to_window_by_title(&self, _title: &str, _treat_as_regex: bool) {
                self.window_ops.fetch_add(1, Ordering::Relaxed);
            }
            fn set_window_rect_by_title(
                &self,
                _title: &str,
                _treat_as_regex: bool,
                _state: i32,
                _rect: Option<crate::primitives::Rect>,
            ) {
                self.window_ops.fetch_add(1, Ordering::Relaxed);
            }
            fn process_exists(&self, _name: &str, _treat_as_regex: bool) -> bool {
                self.process_ops.fetch_add(1, Ordering::Relaxed);
                true
            }
        }

        let host = RecordingHost::default();
        // Already stopped: nothing launches, no error surfaces.
        assert_eq!(
            host.open_url_checked_stoppable("https://example.com", &|| true),
            Ok(())
        );
        host.open_file_stoppable("/tmp/tool", "--flag", false, &|| true);
        assert_eq!(
            host.open_file_checked_stoppable("/tmp/tool", "--flag", true, &|| true),
            Ok(())
        );
        assert_eq!(host.urls.load(Ordering::Relaxed), 0);
        assert_eq!(host.files.load(Ordering::Relaxed), 0);
        // Window query/op defaults gate the same way: a stopped
        // entry enumerates and operates on nothing.
        assert!(!host.window_exists_for_playback_stoppable("x", false, &|| true));
        host.close_window_by_title_stoppable("x", false, &|| true);
        host.switch_to_window_by_title_stoppable("x", false, &|| true);
        host.set_window_rect_by_title_stoppable("x", false, 0, None, &|| true);
        assert_eq!(host.window_ops.load(Ordering::Relaxed), 0);
        // The process query default gates the same way (WAIT FOR
        // PROCESS): a stopped entry enumerates nothing.
        assert!(!host.process_exists_stoppable("x", false, &|| true));
        assert_eq!(host.process_ops.load(Ordering::Relaxed), 0);
        // The checked playback form (IF PROCESS EXISTS) gates
        // the same way, reporting no verdict (`Some(false)`,
        // never the invalid-pattern `None`) for the abort.
        assert_eq!(
            host.process_exists_checked_for_playback_stoppable("x", false, &|| true),
            Some(false)
        );
        assert_eq!(host.process_ops.load(Ordering::Relaxed), 0);

        // Not stopped: each form reaches the plain launch once
        // (the checked defaults route through the unchecked
        // forms recorded here).
        assert_eq!(
            host.open_url_checked_stoppable("https://example.com", &|| false),
            Ok(())
        );
        host.open_file_stoppable("/tmp/tool", "--flag", false, &|| false);
        assert_eq!(
            host.open_file_checked_stoppable("/tmp/tool", "--flag", true, &|| false),
            Ok(())
        );
        assert_eq!(host.urls.load(Ordering::Relaxed), 1);
        assert_eq!(host.files.load(Ordering::Relaxed), 2);
        assert!(host.window_exists_for_playback_stoppable("x", false, &|| false));
        host.close_window_by_title_stoppable("x", false, &|| false);
        host.switch_to_window_by_title_stoppable("x", false, &|| false);
        host.set_window_rect_by_title_stoppable("x", false, 0, None, &|| false);
        assert_eq!(host.window_ops.load(Ordering::Relaxed), 4);
        assert!(host.process_exists_stoppable("x", false, &|| false));
        assert_eq!(host.process_ops.load(Ordering::Relaxed), 1);
        assert_eq!(
            host.process_exists_checked_for_playback_stoppable("x", false, &|| false),
            Some(true)
        );
        assert_eq!(host.process_ops.load(Ordering::Relaxed), 2);
    }
}
