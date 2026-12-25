//! `PlatformHost` + `PlaybackHost` implementation that records every call
//! (method name, debug-formatted args, elapsed-ms timestamp) into a `Vec`
//! for test assertions, and serves configurable return values. Used by the
//! differential test harness (`eng-tests`).

use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::host::{
    warning_line, ClipboardFormatsSnapshot, InputWatch, PlatformHost, PlaybackHost, ScreenCapture,
    ScreenCaptureRgb24, WarningClaim, WarningGate,
};
use crate::primitives::{
    canonical_hotkey_vk, HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect,
};

/// One recorded host call, in call order.
#[derive(Debug, Clone)]
pub struct RecordedCall {
    /// Trait method name, e.g. `"set_cursor_pos"`.
    pub name: &'static str,
    /// Debug-formatted argument list (callbacks recorded as `"<callback>"`).
    pub args: String,
    /// Milliseconds elapsed since the `MockHost` was created.
    pub at_ms: u64,
}

/// RAII token returned by `MockHost::watch_any_input`. Dropping it
/// disarms the watch: `fire_input_watch` discards callbacks whose token
/// was dropped, mirroring real backends where dropping the `InputWatch`
/// cancels the OS-level input watch.
#[derive(Debug)]
pub struct MockInputWatch {
    armed: Arc<AtomicBool>,
}

impl Drop for MockInputWatch {
    fn drop(&mut self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

/// Hotkey callback kept for tests to fire manually.
type MockHotkeyCallback = Box<dyn FnMut() + Send>;

/// Recording `PlatformHost` + `PlaybackHost` for tests and dev tooling.
///
/// All return values are plain configurable fields; mutate them between
/// calls to script host behaviour. Call history and the mutable state live
/// behind `Mutex`/atomics so `&self` trait methods can record and update —
/// `PlatformHost` requires `Send + Sync` (shared via `Arc` between the
/// playback worker and the mouse-poll thread).
///
/// `tick_count` is FROZEN at `tick_ms` (default 0): tests driving timed
/// waits — WAIT FOR / WAIT FOR PROCESS loops poll `tick_count()` — must
/// move the clock themselves, either by assigning `tick_ms` (needs
/// `&mut`/ownership) or [`advance_tick_ms`](Self::advance_tick_ms) (works
/// through a shared `Arc<MockHost>`).
pub struct MockHost {
    calls: Mutex<Vec<RecordedCall>>,
    started: Instant,

    // ---- PlatformHost configuration ----
    cursor_pos: Mutex<Option<(i32, i32)>>,
    clipboard_text: Mutex<Option<String>>,
    /// Return `Some` from `clipboard_snapshot_formats` (text-only fallback
    /// still applies when `false`).
    pub clipboard_formats_supported: bool,
    pub screen_size: (i32, i32),
    pub capture: Option<ScreenCaptureRgb24>,
    /// When `true`, `capture` is the FULL-SCREEN RGB24 image and
    /// `capture_screen_rgb24(rect)` crops `rect` out of it — right/bottom
    /// edges exclusive, negative origins clamped, `None` on an empty
    /// intersection — the same bounds rules as the fixture Rig in
    /// `tests/playback_fixtures.rs`. `get_pixel_rgb` then samples `capture`
    /// (after the `pixel_rgb` override) with bounds checks. The crop can
    /// SHIFT the origin for partially off-fixture rects, so
    /// `capture_screen_rgb24_located` reports the clamped `(x0, y0)`
    /// (bead open-recorder-rs-74h).
    ///
    /// When `false` (default) `capture` is returned verbatim for any rect
    /// — the legacy "scripted return value" behaviour existing tests rely
    /// on (they store a ready-made region image, not a full-screen buffer);
    /// the reported origin is the requested rect's top-left, matching the
    /// "capture IS the region image" semantics.
    pub capture_is_fullscreen: bool,
    pub pixel_rgb: Option<u32>,
    pub foreground_rect: Option<Rect>,
    /// Tri-state `foreground_window_rect_strict` override. `None`
    /// (default) derives from `foreground_rect` exactly like the trait
    /// default (`Some(rect)` -> `Some(Some(rect))`, `None` -> `None`);
    /// `Some(inner)` is returned verbatim, so `Some(None)` scripts the
    /// "window exists but the rect query failed -> skip the move" arm
    /// that `foreground_rect` alone cannot express.
    pub foreground_rect_strict: Option<Option<Rect>>,
    pub foreground_title: Option<String>,
    pub foreground_special: bool,
    pub titles: Vec<String>,
    /// `window_info_by_title` override (`GetHwndByCaption` +
    /// `GetWindowState` + `GetWndPosition` probe): returned verbatim.
    /// `None` (default) = no matching window, same as the trait default.
    pub window_info_by_title_result: Option<(i32, Rect)>,
    pub window_exists_result: bool,
    /// `process_names` dropdown source (EditWaitProcessForm). Empty by
    /// default like the trait; set to script the process list.
    pub process_names: Vec<String>,
    pub process_exists_result: bool,
    pub wait_cursor: bool,
    pub buttons_swapped: bool,
    pub tick_ms: i64,
    /// Accumulated by [`advance_tick_ms`](Self::advance_tick_ms) and added
    /// to `tick_ms` in `tick_count` — the `&self` way to move the frozen
    /// clock through a shared `Arc<MockHost>`.
    tick_offset: AtomicI64,
    /// Result `block_input(true)` reports (default `false` =
    /// cannot block, like the trait default).
    pub block_input_result: bool,
    /// Result `block_input(false)` reports (default `true` =
    /// release confirmed, like a host that never blocked).
    /// Clear it (with `block_input_result` set) to script a
    /// release the host refuses.
    pub block_input_release_result: bool,
    last_injected_ms: AtomicI64,
    pub hotkey_registration_ok: bool,
    pub watch_supported: bool,
    /// Return `Some` from `watch_mouse_moves` (default `false` = engine
    /// uses its cursor poll, like off-Windows backends).
    pub mouse_watch_supported: bool,
    /// `open_url_checked` result override. `None` (default) = success,
    /// matching the trait default (`open_url` + `Ok(())`). `Some(Err(..))`
    /// scripts the `OPEN WEBSITE` launch-failure path.
    pub open_url_checked_result: Option<Result<(), String>>,
    /// `open_file_checked` result override, same convention as
    /// [`Self::open_url_checked_result`].
    pub open_file_checked_result: Option<Result<(), String>>,

    // ---- PlaybackHost configuration ----
    is_stopped: AtomicBool,
    pub confirm_yes_no_result: bool,
    pub prompt_string_result: String,
    pub prompt_int_result: Option<i32>,

    // Callbacks handed to us, kept so tests can fire them. Each entry is
    // paired with the `MockInputWatch`'s armed flag so a dropped watch
    // cancels its pending callback like the real backends.
    hotkeys: Mutex<Vec<(i32, HotkeyModifiers, MockHotkeyCallback)>>,
    /// `(vk, mods)` chords currently inside `press_hotkey_inner` dispatch:
    /// the table entry is removed while the callback runs, but the OS
    /// still holds the registration — so `try_register_hotkey` must fail
    /// for the same chord (ERROR_HOTKEY_ALREADY_REGISTERED) and
    /// `unregister_hotkey(s)` must mark it cancelled instead of hitting
    /// an empty table.
    hotkeys_in_flight: Mutex<std::collections::HashSet<(i32, HotkeyModifiers)>>,
    /// In-flight chords whose callback unregistered them mid-press;
    /// consumed by `press_hotkey_inner` to skip the level-triggered
    /// reinsert (the hotkey stays unregistered, like Win32).
    hotkeys_cancelled: Mutex<std::collections::HashSet<(i32, HotkeyModifiers)>>,
    input_watches: Mutex<Vec<(Box<dyn FnMut() + Send>, Arc<AtomicBool>)>>,
    mouse_move_watches: Mutex<Vec<(Box<dyn FnMut(i64) + Send>, Arc<AtomicBool>)>>,
    /// Queued `take_backend_warnings` payloads (see
    /// `push_backend_warning`).
    backend_warnings: Mutex<Vec<String>>,
    warning_gate: Mutex<WarningGate>,
}

impl Default for MockHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MockHost {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            started: Instant::now(),
            cursor_pos: Mutex::new(None),
            clipboard_text: Mutex::new(None),
            clipboard_formats_supported: false,
            screen_size: (0, 0),
            capture: None,
            capture_is_fullscreen: false,
            pixel_rgb: None,
            foreground_rect: None,
            foreground_rect_strict: None,
            foreground_title: None,
            foreground_special: false,
            titles: Vec::new(),
            window_info_by_title_result: None,
            window_exists_result: false,
            process_names: Vec::new(),
            process_exists_result: false,
            wait_cursor: false,
            buttons_swapped: false,
            tick_ms: 0,
            tick_offset: AtomicI64::new(0),
            block_input_result: false,
            block_input_release_result: true,
            last_injected_ms: AtomicI64::new(0),
            hotkey_registration_ok: false,
            watch_supported: false,
            mouse_watch_supported: false,
            open_url_checked_result: None,
            open_file_checked_result: None,
            is_stopped: AtomicBool::new(false),
            confirm_yes_no_result: false,
            prompt_string_result: String::new(),
            prompt_int_result: None,
            hotkeys: Mutex::new(Vec::new()),
            hotkeys_in_flight: Mutex::new(std::collections::HashSet::new()),
            hotkeys_cancelled: Mutex::new(std::collections::HashSet::new()),
            input_watches: Mutex::new(Vec::new()),
            mouse_move_watches: Mutex::new(Vec::new()),
            backend_warnings: Mutex::new(Vec::new()),
            warning_gate: Mutex::new(WarningGate::default()),
        }
    }

    fn record(&self, name: &'static str, args: String) {
        let at_ms = self.started.elapsed().as_millis() as u64;
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall { name, args, at_ms });
    }

    /// All recorded calls, in order.
    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }

    /// Just the method names, in order — handy for `assert_eq!` on sequences.
    pub fn call_names(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().iter().map(|c| c.name).collect()
    }

    /// Recorded calls filtered to one method name.
    pub fn calls_named(&self, name: &str) -> Vec<RecordedCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.name == name)
            .cloned()
            .collect()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    pub fn set_is_stopped(&self, stopped: bool) {
        self.is_stopped.store(stopped, Ordering::SeqCst);
    }

    /// Advance the fake tick clock by `delta` ms — the `&self` counterpart
    /// of assigning `tick_ms`, for tests driving timed waits
    /// (WAIT FOR / WAIT FOR PROCESS loops read `tick_count()`) through a
    /// shared `Arc<MockHost>`. `tick_ms` itself is unchanged; the offset
    /// accumulates on top of it.
    /// Queue a backend degradation warning for the next
    /// `take_backend_warnings` drain (portal-denial simulation).
    pub fn push_backend_warning(&self, text: impl Into<String>) {
        self.backend_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text.into());
    }

    pub fn advance_tick_ms(&self, delta: i64) {
        self.tick_offset.fetch_add(delta, Ordering::Relaxed);
    }

    /// Set the tick count `last_injected_input_ms` reports — drives the
    /// playback pause-on-mouse poller's `INJECTED_MOVE_GRACE_MS` branch
    /// (cursor moves within 100ms of "injected" input are ignored).
    pub fn set_last_injected_input_ms(&self, ms: i64) {
        self.last_injected_ms.store(ms, Ordering::SeqCst);
    }

    /// Current fake tick WITHOUT recording a `tick_count` call — the mock
    /// counterpart of the real backends' `touch_injected`. Injection
    /// methods (`set_cursor_pos`/`send_key`/`send_mouse_button`, and
    /// `send_keybd_event` via its `send_key` forward) stamp
    /// `last_injected_input_ms` with this. The stamp is absolute, so
    /// tests age it out of the `INJECTED_MOVE_GRACE_MS` window by moving
    /// the clock forward via [`advance_tick_ms`](Self::advance_tick_ms)
    /// or `tick_ms`.
    fn touch_injected(&self) {
        let now = self
            .tick_ms
            .wrapping_add(self.tick_offset.load(Ordering::Relaxed));
        self.last_injected_ms.store(now, Ordering::Relaxed);
    }

    /// Fire the `on_press` callback of the most recent successful
    /// `try_register_hotkey` for `vk`, if any. Returns whether one ran.
    ///
    /// Matches on the VK code alone — kept for callers that only know
    /// the key. Two chords can share a vk with different modifiers
    /// (e.g. `F5` vs `Ctrl+F5`); prefer
    /// [`press_registered_hotkey_chord`](Self::press_registered_hotkey_chord),
    /// which mirrors real OS dispatch keyed on the full `(vk, mods)` pair.
    ///
    /// Hotkeys are LEVEL-TRIGGERED like the OS backends: the registration
    /// survives the press, so a second press of the same chord fires the
    /// callback again (previously the entry was consumed one-shot). The
    /// entry is dropped only when the callback itself unregisters its own
    /// chord during dispatch (tracked per-chord via `hotkeys_in_flight` /
    /// `hotkeys_cancelled`), e.g. an abort chord whose callback stops
    /// playback and unregisters. Unregistering a DIFFERENT chord mid-press
    /// no longer loses the pressed chord's registration.
    pub fn press_registered_hotkey(&self, vk: i32) -> bool {
        self.press_hotkey_inner(vk, None)
    }

    /// [`press_registered_hotkey`](Self::press_registered_hotkey) keyed on
    /// the full `(vk, mods)` chord — the pair the OS backends dispatch on
    /// (Win32 `RegisterHotKey` requires the exact modifier set; the macOS
    /// tap uses subset matching `(current & mods) == mods` with the
    /// most specific match winning, so this helper's exact match is
    /// the stricter of the two).
    pub fn press_registered_hotkey_chord(&self, vk: i32, mods: HotkeyModifiers) -> bool {
        self.press_hotkey_inner(vk, Some(mods.canonical()))
    }

    fn press_hotkey_inner(&self, vk: i32, mods: Option<HotkeyModifiers>) -> bool {
        let (pos, chord, mut cb) = {
            let mut hotkeys = self.hotkeys.lock().unwrap();
            match hotkeys
                .iter()
                .rposition(|(k, m, _)| *k == vk && mods.map_or(true, |want| *m == want))
            {
                Some(pos) => {
                    let (k, m, c) = hotkeys.remove(pos);
                    (pos, (k, m), c)
                }
                None => return false,
            }
        };
        // The OS still holds the registration while the hotkey proc runs:
        // mark the chord in-flight so a same-chord re-register fails and
        // an unregister cancels the re-arm below.
        self.hotkeys_in_flight.lock().unwrap().insert(chord);
        // `PlatformHost::try_register_hotkey` contract: impls MUST
        // contain callback panics (the OS backends dispatch on
        // input-hook/tap threads where unwinding is UB). The mock fires
        // synchronously, but tests must observe the same containment.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
        let cancelled = {
            self.hotkeys_in_flight.lock().unwrap().remove(&chord);
            self.hotkeys_cancelled.lock().unwrap().remove(&chord)
        };
        if !cancelled {
            let mut hotkeys = self.hotkeys.lock().unwrap();
            let ins = pos.min(hotkeys.len());
            hotkeys.insert(ins, (chord.0, chord.1, cb));
        }
        true
    }

    /// Dequeue the callback registered for `vk` WITHOUT firing it —
    /// a press the OS/backend already accepted whose dispatch is
    /// still queued while teardown unregisters (and possibly
    /// re-arms) the chord. Firing the returned callback afterwards
    /// is that late dispatch.
    pub fn take_queued_hotkey_callback(&self, vk: i32) -> Option<Box<dyn FnMut() + Send>> {
        let mut hotkeys = self.hotkeys.lock().unwrap();
        let pos = hotkeys.iter().rposition(|(k, _, _)| *k == vk)?;
        Some(hotkeys.remove(pos).2)
    }

    /// Fire the callback passed to `watch_any_input`, simulating user input.
    /// Returns whether a watch callback was pending. Callbacks whose
    /// `MockInputWatch` was dropped are discarded first — real backends
    /// cancel the watch on drop, so they never fire.
    pub fn fire_input_watch(&self) -> bool {
        let cb = {
            let mut watches = self.input_watches.lock().unwrap();
            watches.retain(|(_, armed)| armed.load(Ordering::SeqCst));
            watches.pop().map(|(cb, _)| cb)
        };
        if let Some(mut cb) = cb {
            cb();
            true
        } else {
            false
        }
    }

    /// Fire every live `watch_mouse_moves` callback with event tick
    /// `tick_ms`, simulating one physical mouse move. Returns whether
    /// any watch was live; dropped watches are discarded first.
    pub fn fire_mouse_move(&self, tick_ms: i64) -> bool {
        let mut watches = self.mouse_move_watches.lock().unwrap();
        watches.retain(|(_, armed)| armed.load(Ordering::SeqCst));
        for (cb, _) in watches.iter_mut() {
            cb(tick_ms);
        }
        !watches.is_empty()
    }
}

impl PlatformHost for MockHost {
    // ---- cursor / mouse ----
    fn set_cursor_pos(&self, x: i32, y: i32) {
        self.record("set_cursor_pos", format!("({x}, {y})"));
        *self.cursor_pos.lock().unwrap() = Some((x, y));
        self.touch_injected();
    }

    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        self.record("get_cursor_pos", "()".into());
        *self.cursor_pos.lock().unwrap()
    }

    fn send_mouse_button(&self, code: MouseEventCodes, delta: i32) {
        self.record("send_mouse_button", format!("({code:?}, delta={delta})"));
        self.touch_injected();
    }

    fn mouse_buttons_swapped(&self) -> bool {
        self.record("mouse_buttons_swapped", "()".into());
        self.buttons_swapped
    }

    // ---- keyboard ----
    fn send_key(&self, vk: i32, event: KeyboardEventType) {
        self.record("send_key", format!("(vk={vk}, {event:?})"));
        self.touch_injected();
    }

    // `send_keybd_event` deliberately uses the trait default
    // (`send_keybd_event` -> `send_key`): backends without a
    // `keybd_event` distinction (macOS, headless) record/observe the
    // chord through `send_key`, and the mock's call-log must match that
    // observable behaviour rather than inventing a Windows-only name.
    // The `last_injected_input_ms` stamp still applies — it happens
    // inside `send_key`.

    fn try_register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        self.record("try_register_hotkey", format!("(vk={vk}, mods={mods:?})"));
        // Mirror the real backends: stray modifier bits are
        // dropped when arming, so duplicate/unregister matching
        // is on the canonical chord.
        let mods = mods.canonical();
        if self.hotkey_registration_ok {
            // Win32 `RegisterHotKey` fails with ERROR_HOTKEY_ALREADY_REGISTERED
            // when the chord is already held — including by ourselves, and
            // including a chord whose press callback is still running
            // (`hotkeys_in_flight`: the table entry is out for dispatch but
            // the OS registration is still held).
            // Alias VK spellings arm the same physical key, so the
            // duplicate check compares the effective chord — a
            // second spelling must fail here, not double-arm and
            // dispatch unpredictably.
            let held = {
                let hotkeys = self.hotkeys.lock().unwrap();
                hotkeys.iter().any(|(k, m, _)| {
                    canonical_hotkey_vk(*k) == canonical_hotkey_vk(vk) && *m == mods
                })
            } || self
                .hotkeys_in_flight
                .lock()
                .unwrap()
                .iter()
                .any(|(k, m)| canonical_hotkey_vk(*k) == canonical_hotkey_vk(vk) && *m == mods);
            if held {
                return false;
            }
            self.hotkeys.lock().unwrap().push((vk, mods, on_press));
            true
        } else {
            false
        }
    }

    fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
        self.record("unregister_hotkey", format!("(vk={vk}, mods={mods:?})"));
        let chord = (vk, mods.canonical());
        // A chord mid-dispatch has no table entry; flag it so
        // `press_hotkey_inner` does not re-arm it afterwards — Win32
        // `UnregisterHotKey` succeeds and the hotkey stays gone.
        // Match on the effective chord (alias VK spellings are one
        // physical chord, like the register duplicate check), and
        // flag the in-flight entry's own spelling so the dispatch
        // tail recognises the cancellation.
        let in_flight = self
            .hotkeys_in_flight
            .lock()
            .unwrap()
            .iter()
            .find(|(k, m)| canonical_hotkey_vk(*k) == canonical_hotkey_vk(vk) && *m == chord.1)
            .copied();
        if let Some(in_flight) = in_flight {
            self.hotkeys_cancelled.lock().unwrap().insert(in_flight);
            return;
        }
        // Stored entries carry canonical mods; compare the
        // effective chord so unregistering via a stray-bits or
        // alias-VK spelling removes the registration, like the
        // real backends.
        self.hotkeys.lock().unwrap().retain(|(k, m, _)| {
            !(canonical_hotkey_vk(*k) == canonical_hotkey_vk(vk) && *m == chord.1)
        });
    }

    fn unregister_hotkeys(&self) {
        self.record("unregister_hotkeys", "()".into());
        self.hotkeys.lock().unwrap().clear();
        // Cancel every in-flight press too — Win32 unregisters all,
        // including the hotkey whose callback is currently running. The
        // in-flight set is cleared so a same-callback re-register AFTER
        // the unregister succeeds, like the OS.
        let mut inflight = self.hotkeys_in_flight.lock().unwrap();
        let mut cancelled = self.hotkeys_cancelled.lock().unwrap();
        cancelled.extend(inflight.iter().copied());
        inflight.clear();
    }

    fn watch_any_input(&self, on_input: Box<dyn FnMut() + Send>) -> Option<Box<dyn InputWatch>> {
        self.record("watch_any_input", "<callback>".into());
        if self.watch_supported {
            let armed = Arc::new(AtomicBool::new(true));
            self.input_watches
                .lock()
                .unwrap()
                .push((on_input, armed.clone()));
            Some(Box::new(MockInputWatch { armed }))
        } else {
            None
        }
    }

    fn watch_mouse_moves(
        &self,
        on_move: Box<dyn FnMut(i64) + Send>,
    ) -> Option<Box<dyn InputWatch>> {
        self.record("watch_mouse_moves", "<callback>".into());
        if self.mouse_watch_supported {
            let armed = Arc::new(AtomicBool::new(true));
            self.mouse_move_watches
                .lock()
                .unwrap()
                .push((on_move, armed.clone()));
            Some(Box::new(MockInputWatch { armed }))
        } else {
            None
        }
    }

    // ---- clipboard ----
    fn clipboard_get_text(&self) -> Option<String> {
        self.record("clipboard_get_text", "()".into());
        self.clipboard_text.lock().unwrap().clone()
    }

    fn clipboard_set_text(&self, text: &str) {
        self.record("clipboard_set_text", format!("({text:?})"));
        *self.clipboard_text.lock().unwrap() = Some(text.to_string());
    }

    fn clipboard_clear(&self) {
        self.record("clipboard_clear", "()".into());
        // Real backends (`ClipboardClear` = open + EmptyClipboard +
        // close) leave an EMPTY-but-readable clipboard: the next
        // `clipboard_get_text` returns `Some("")`, never `None` —
        // `None` is reserved for hosts that can't read back at all
        // (headless default). Setting `None` here made mock
        // clipboard-dance tests observe the "can't read" path the real
        // backends never take (w2-backend-semantics 4.1 / bead
        // `open-recorder-rs-qa3`).
        *self.clipboard_text.lock().unwrap() = Some(String::new());
    }

    fn clipboard_snapshot_formats(&self) -> Option<Box<dyn Any + Send>> {
        self.record("clipboard_snapshot_formats", "()".into());
        // Snapshot the observable clipboard state (the text channel) so
        // `clipboard_restore_formats` round-trips it — the real backends
        // snapshot ALL formats; the mock's surface is text.
        self.clipboard_formats_supported.then(|| {
            Box::new(MockClipboardSnapshot {
                text: self.clipboard_text.lock().unwrap().clone(),
            }) as Box<dyn Any + Send>
        })
    }
    fn clipboard_snapshot_formats_capped(&self, max_bytes: usize) -> ClipboardFormatsSnapshot {
        self.record(
            "clipboard_snapshot_formats_capped",
            format!("({max_bytes})"),
        );
        if !self.clipboard_formats_supported {
            return ClipboardFormatsSnapshot::Unsupported;
        }
        // The mock's only format payload is its text channel.
        let text = self.clipboard_text.lock().unwrap().clone();
        if text.as_deref().is_some_and(|t| t.len() > max_bytes) {
            return ClipboardFormatsSnapshot::TooLarge;
        }
        if text.is_none() {
            // Unreadable (`None`, vs empty-but-readable
            // `Some("")`): nothing was retained, so this is a
            // partial snapshot like the Windows backend's
            // open/enumeration failure — reporting a clean
            // snapshot would let the dance "restore" the
            // unreadable state over the typed text with no
            // lost-contents warning.
            return ClipboardFormatsSnapshot::Partial;
        }
        ClipboardFormatsSnapshot::Snapshot(Box::new(MockClipboardSnapshot { text }))
    }

    fn clipboard_restore_formats(&self, snapshot: Box<dyn Any + Send>) {
        let _ = self.clipboard_try_restore_formats(snapshot);
    }

    fn clipboard_try_restore_formats(&self, snapshot: Box<dyn Any + Send>) -> bool {
        self.record(
            "clipboard_restore_formats",
            format!("<{} bytes>", snapshot_size_hint(&snapshot)),
        );
        match snapshot.downcast::<MockClipboardSnapshot>() {
            Ok(snap) => {
                *self.clipboard_text.lock().unwrap() = snap.text.clone();
                true
            }
            // Foreign payload: nothing was restored, so report
            // the loss like the Windows backend instead of
            // passing it off as a clean restore.
            Err(_) => false,
        }
    }

    // ---- screen ----
    fn screen_width(&self) -> i32 {
        self.record("screen_width", "()".into());
        self.screen_size.0
    }

    fn screen_height(&self) -> i32 {
        self.record("screen_height", "()".into());
        self.screen_size.1
    }

    fn capture_screen_rgb24(&self, rect: Rect) -> Option<ScreenCaptureRgb24> {
        self.capture_screen_rgb24_located(rect).map(|cap| cap.image)
    }

    fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
        self.record("capture_screen_rgb24", format!("({rect:?})"));
        let full = self.capture.clone()?;
        if !self.capture_is_fullscreen {
            // Legacy scripted-return mode: `capture` IS the region image.
            return Some(ScreenCapture {
                origin_x: rect.left,
                origin_y: rect.top,
                image: full,
            });
        }
        // Fixture-Rig bounds rules: `rect` edges are exclusive on
        // right/bottom (callers pass `x1 + 1` / `y1 + 1`); crops the
        // stored full-screen image.
        let x0 = rect.left.max(0);
        let y0 = rect.top.max(0);
        let x1 = rect.right.min(full.width);
        let y1 = rect.bottom.min(full.height);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let w = full.width as usize;
        let mut rgb24 = Vec::with_capacity(((x1 - x0) * (y1 - y0) * 3) as usize);
        for y in y0..y1 {
            let row = ((y as usize) * w + x0 as usize) * 3;
            let row_end = ((y as usize) * w + x1 as usize) * 3;
            rgb24.extend_from_slice(&full.rgb24[row..row_end]);
        }
        Some(ScreenCapture {
            // The crop clamps negative edges to the fixture origin —
            // buffer pixel (0,0) is global (x0, y0), which can differ
            // from the requested rect's top-left (bead 74h).
            origin_x: x0,
            origin_y: y0,
            image: ScreenCaptureRgb24 {
                width: x1 - x0,
                height: y1 - y0,
                rgb24,
            },
        })
    }

    fn get_pixel_rgb(&self, x: i32, y: i32) -> Option<u32> {
        self.record("get_pixel_rgb", format!("({x}, {y})"));
        if let Some(p) = self.pixel_rgb {
            return Some(p);
        }
        if !self.capture_is_fullscreen {
            return None;
        }
        let cap = self.capture.clone()?;
        if x < 0 || y < 0 || x >= cap.width || y >= cap.height {
            return None;
        }
        let i = ((y * cap.width + x) * 3) as usize;
        let b = cap.rgb24.get(i..i + 3)?;
        Some(((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32)
    }

    fn get_foreground_window_rect(&self) -> Option<Rect> {
        self.record("get_foreground_window_rect", "()".into());
        self.foreground_rect
    }

    fn foreground_window_rect_strict(&self) -> Option<Option<Rect>> {
        self.record("foreground_window_rect_strict", "()".into());
        match self.foreground_rect_strict {
            Some(strict) => Some(strict),
            None => self.foreground_rect.map(Some),
        }
    }

    fn is_foreground_window_special(&self) -> bool {
        self.record("is_foreground_window_special", "()".into());
        self.foreground_special
    }

    // ---- windows ----
    fn window_titles(&self) -> Vec<String> {
        self.record("window_titles", "()".into());
        self.titles.clone()
    }

    fn foreground_window_title(&self) -> Option<String> {
        self.record("foreground_window_title", "()".into());
        self.foreground_title.clone()
    }

    fn window_info_by_title(&self, caption: &str) -> Option<(i32, Rect)> {
        self.record("window_info_by_title", format!("({caption:?})"));
        self.window_info_by_title_result
    }

    fn window_exists(&self, title: &str, treat_as_regex: bool) -> bool {
        self.record(
            "window_exists",
            format!("({title:?}, regex={treat_as_regex})"),
        );
        self.window_exists_result
    }

    fn close_window_by_title(&self, title: &str, treat_as_regex: bool) {
        self.record(
            "close_window_by_title",
            format!("({title:?}, regex={treat_as_regex})"),
        );
    }

    fn switch_to_window_by_title(&self, title: &str, treat_as_regex: bool) {
        self.record(
            "switch_to_window_by_title",
            format!("({title:?}, regex={treat_as_regex})"),
        );
    }

    fn set_window_rect_by_title(
        &self,
        title: &str,
        treat_as_regex: bool,
        state: i32,
        rect: Option<Rect>,
    ) {
        self.record(
            "set_window_rect_by_title",
            format!("({title:?}, regex={treat_as_regex}, state={state}, rect={rect:?})"),
        );
    }

    // ---- processes ----
    fn process_names(&self) -> Vec<String> {
        self.record("process_names", "()".into());
        self.process_names.clone()
    }

    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        self.record(
            "process_exists",
            format!("({name:?}, regex={treat_as_regex})"),
        );
        self.process_exists_result
    }

    // ---- misc ----
    fn is_wait_cursor(&self) -> bool {
        self.record("is_wait_cursor", "()".into());
        self.wait_cursor
    }

    fn wait_cursor_supported(&self) -> bool {
        true
    }

    fn open_url(&self, url: &str) {
        self.record("open_url", format!("({url:?})"));
    }

    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        // Route through `open_url` so the call log keeps the
        // `"open_url"` name the trait default produced, then apply the
        // scripted result (`None` = success).
        self.open_url(url);
        self.open_url_checked_result.clone().unwrap_or(Ok(()))
    }

    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        self.record(
            "open_file",
            format!("({path:?}, args={arguments:?}, admin={run_as_admin})"),
        );
    }

    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        // Same call-log convention as `open_url_checked`.
        self.open_file(path, arguments, run_as_admin);
        self.open_file_checked_result.clone().unwrap_or(Ok(()))
    }

    fn shutdown_system(&self, code: i32) {
        self.record("shutdown_system", format!("(code={code})"));
    }

    fn lock_workstation(&self) {
        self.record("lock_workstation", "()".into());
    }

    fn tick_count(&self) -> i64 {
        self.record("tick_count", "()".into());
        self.tick_ms
            .wrapping_add(self.tick_offset.load(Ordering::Relaxed))
    }

    fn time_begin_period(&self, ms: u32) {
        self.record("time_begin_period", format!("({ms})"));
    }

    fn time_end_period(&self, ms: u32) {
        self.record("time_end_period", format!("({ms})"));
    }

    fn set_keep_awake(&self, awake: bool) {
        self.record("set_keep_awake", format!("(awake={awake})"));
    }

    fn block_input(&self, block: bool) -> bool {
        self.record("block_input", format!("(block={block})"));
        if block {
            self.block_input_result
        } else {
            self.block_input_release_result
        }
    }

    fn last_injected_input_ms(&self) -> i64 {
        self.record("last_injected_input_ms", "()".into());
        self.last_injected_ms.load(Ordering::Relaxed)
    }

    fn queue_backend_warning(&self, key: &str, msg: String) {
        // Mirror the real backends: dedup by kind+subject and
        // cap dialogs, so tests see the same queue the GUI gets.
        let claim = self
            .warning_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .claim(key, &msg);
        match claim {
            WarningClaim::Show { occurrence } => {
                // Mirror the real backends' bounded/escaped
                // rendering; dedup above keyed on the raw message.
                let line = warning_line(&msg, occurrence);
                self.record("queue_backend_warning", format!("({key:?}, {line:?})"));
                self.backend_warnings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line);
            }
            WarningClaim::Duplicate => {}
            WarningClaim::Capped { summary, .. } => {
                if let Some(summary) = summary {
                    self.record("queue_backend_warning", format!("({key:?}, {summary:?})"));
                    self.backend_warnings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(summary.to_string());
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
    fn connect_vpn(&self, name: &str) {
        self.record("connect_vpn", format!("({name:?})"));
    }
}

/// Opaque payload boxed by `clipboard_snapshot_formats`: carries the
/// mock's observable clipboard state (the text channel) so
/// `clipboard_restore_formats` can round-trip it.
#[derive(Debug)]
struct MockClipboardSnapshot {
    text: Option<String>,
}

/// Best-effort size hint for an opaque clipboard snapshot payload.
fn snapshot_size_hint(snapshot: &Box<dyn Any + Send>) -> usize {
    if let Some(s) = snapshot.downcast_ref::<MockClipboardSnapshot>() {
        s.text.as_ref().map_or(0, |t| t.len())
    } else if let Some(v) = snapshot.downcast_ref::<Vec<u8>>() {
        v.len()
    } else {
        0
    }
}

impl PlaybackHost for MockHost {
    fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::SeqCst)
    }

    fn pause_playback(&mut self) {
        self.record("pause_playback", "()".into());
    }

    fn resume_playback(&mut self) {
        self.record("resume_playback", "()".into());
    }

    fn stop_playback(&mut self) {
        self.record("stop_playback", "()".into());
        self.is_stopped.store(true, Ordering::SeqCst);
    }

    fn pause_play_wait_for_user(&mut self) {
        self.record("pause_play_wait_for_user", "()".into());
    }

    fn resume_play_wait_for_user(&mut self) {
        self.record("resume_play_wait_for_user", "()".into());
    }

    fn show_message(&self, text: &str) {
        self.record("show_message", format!("({text:?})"));
    }

    fn confirm_yes_no(&self, text: &str) -> bool {
        self.record("confirm_yes_no", format!("({text:?})"));
        self.confirm_yes_no_result
    }

    fn prompt_string(&self, text: &str, multiline: bool) -> String {
        self.record(
            "prompt_string",
            format!("({text:?}, multiline={multiline})"),
        );
        self.prompt_string_result.clone()
    }

    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        self.record("prompt_int", format!("({text:?}, default={default_value})"));
        self.prompt_int_result.unwrap_or(default_value)
    }

    /// Recorded, then executed inline — the mock has no UI thread to marshal to.
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        self.record("run_on_ui_thread", "<callback>".into());
        action();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::KeyboardEventType;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn backend_warnings_queue_bounded_escaped_line_dedup_on_raw() {
        // Mirror the real backends: the queued/recorded warning
        // is one bounded escaped line, dedup keys on the raw
        // message (subjects rendering alike past the elision
        // still queue separately, exact repeats do not), and
        // ordinary short warnings stay verbatim.
        let host = MockHost::new();
        host.queue_backend_warning("k", "plain warning".to_string());
        host.queue_backend_warning("k", "forged\nline\u{202e}".to_string());
        let long_a = format!("{}a{}", "x".repeat(500), "y".repeat(500));
        let long_b = format!("{}b{}", "x".repeat(500), "y".repeat(500));
        host.queue_backend_warning("k", long_a.clone());
        host.queue_backend_warning("k", long_b);
        host.queue_backend_warning("k", long_a);
        let warnings = host.take_backend_warnings();
        assert_eq!(warnings.len(), 4, "warnings: {warnings:?}");
        assert_eq!(warnings[0], "plain warning");
        assert_eq!(warnings[1], "forged\\nline\\u{202e}");
        assert_eq!(warnings[2], warnings[3]);
        assert!(warnings[2].chars().count() <= 384);
        assert!(warnings.iter().all(|w| !w.contains('\n')));
    }

    #[test]
    fn records_calls_in_order() {
        let host = MockHost::new();
        host.set_cursor_pos(10, 20);
        host.send_key(0x41, KeyboardEventType::KeyDown);
        host.clipboard_set_text("hi");
        assert_eq!(
            host.call_names(),
            vec!["set_cursor_pos", "send_key", "clipboard_set_text"]
        );
        let first = &host.calls()[0];
        assert_eq!(first.name, "set_cursor_pos");
        assert!(first.args.contains("10"));
    }

    #[test]
    fn configurable_return_values() {
        let mut host = MockHost::new();
        host.screen_size = (1920, 1080);
        host.titles = vec!["a".into(), "b".into()];
        host.process_exists_result = true;
        host.pixel_rgb = Some(0x112233);
        *host.clipboard_text.lock().unwrap() = Some("clip".into());

        assert_eq!(host.screen_width(), 1920);
        assert_eq!(host.screen_height(), 1080);
        assert_eq!(host.window_titles(), vec!["a".to_string(), "b".to_string()]);
        assert!(host.process_exists("p", false));
        assert_eq!(host.get_pixel_rgb(0, 0), Some(0x112233));
        assert_eq!(host.clipboard_get_text().as_deref(), Some("clip"));
    }

    #[test]
    fn clipboard_set_updates_get() {
        let host = MockHost::new();
        host.clipboard_set_text("hello");
        assert_eq!(host.clipboard_get_text().as_deref(), Some("hello"));
        host.clipboard_clear();
        // Real backends read an emptied clipboard as `Some("")`, not
        // `None` (w2 4.1) — `None` means "can't read back".
        assert_eq!(host.clipboard_get_text().as_deref(), Some(""));
    }

    #[test]
    fn playback_state_and_prompts() {
        let mut host = MockHost::new();
        assert!(!host.is_stopped());
        host.set_is_stopped(true);
        assert!(host.is_stopped());

        host.confirm_yes_no_result = true;
        host.prompt_string_result = "answer".into();
        host.prompt_int_result = Some(42);
        assert!(host.confirm_yes_no("ok?"));
        assert_eq!(host.prompt_string("s?", false), "answer");
        assert_eq!(host.prompt_int("i?", 1), 42);
        assert_eq!(host.prompt_int("i?", 1), 42);
        host.prompt_int_result = None;
        assert_eq!(host.prompt_int("i?", 9), 9);

        host.stop_playback();
        assert!(host.is_stopped());
    }

    #[test]
    fn hotkey_registration_and_press() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let fired = Arc::new(AtomicBool::new(false));
        let fired2 = fired.clone();
        let ok = host.try_register_hotkey(
            0x41,
            HotkeyModifiers::default(),
            Box::new(move || fired2.store(true, Ordering::SeqCst)),
        );
        assert!(ok);
        assert!(!fired.load(Ordering::SeqCst));
        assert!(host.press_registered_hotkey(0x41));
        assert!(fired.load(Ordering::SeqCst));
        // Level-triggered like the OS backends: the registration
        // survives the press, so a second press fires again.
        assert!(host.press_registered_hotkey(0x41));
        // Unregistering removes it for good.
        host.unregister_hotkey(0x41, HotkeyModifiers::default());
        assert!(!host.press_registered_hotkey(0x41));
    }

    #[test]
    fn chord_press_matches_vk_and_modifiers() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let plain = Arc::new(AtomicBool::new(false));
        let ctrl = Arc::new(AtomicBool::new(false));
        let (p, c) = (plain.clone(), ctrl.clone());
        // Two chords sharing vk 0x70 (F1) with different modifiers —
        // like the OS backends, dispatch must pick by the full pair.
        assert!(host.try_register_hotkey(
            0x70,
            HotkeyModifiers::NONE,
            Box::new(move || p.store(true, Ordering::SeqCst)),
        ));
        assert!(host.try_register_hotkey(
            0x70,
            HotkeyModifiers::CONTROL,
            Box::new(move || c.store(true, Ordering::SeqCst)),
        ));
        assert!(host.press_registered_hotkey_chord(0x70, HotkeyModifiers::CONTROL));
        assert!(ctrl.load(Ordering::SeqCst));
        assert!(!plain.load(Ordering::SeqCst));
        // Wrong modifiers -> no press.
        assert!(!host.press_registered_hotkey_chord(0x70, HotkeyModifiers::SHIFT));
        // vk-only helper still fires the most recent registration for
        // the key (legacy behaviour for callers without a chord).
        assert!(host.press_registered_hotkey(0x70));
        assert!(plain.load(Ordering::SeqCst) || ctrl.load(Ordering::SeqCst));
    }

    #[test]
    fn stray_modifier_bits_collide_with_canonical_chord() {
        // Like the real backends, stray stored bits are dropped
        // when arming: re-registering the same effective chord
        // fails, and unregistering via either spelling removes it.
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        assert!(host.try_register_hotkey(
            0x51,
            HotkeyModifiers(0x100 | HotkeyModifiers::CONTROL.0),
            Box::new(|| {}),
        ));
        assert!(!host.try_register_hotkey(0x51, HotkeyModifiers::CONTROL, Box::new(|| {}),));
        host.unregister_hotkey(0x51, HotkeyModifiers::CONTROL);
        // Alias VK spellings are one effective chord too: the
        // second spelling fails instead of double-arming.
        assert!(host.try_register_hotkey(0x10, HotkeyModifiers::CONTROL, Box::new(|| {}),));
        assert!(!host.try_register_hotkey(0xA0, HotkeyModifiers::CONTROL, Box::new(|| {}),));
        // Unregistering via a stray-bits spelling removes the chord
        // it registered (promote-duplicate relies on this).
        host.unregister_hotkey(0x10, HotkeyModifiers(0x4000 | 2));
        assert!(host.try_register_hotkey(0xA0, HotkeyModifiers::CONTROL, Box::new(|| {}),));
        // Unregistering via the OTHER alias spelling removes the
        // registration too — dedup is effective-chord based, so
        // removal must be, or the entry squats the chord.
        host.unregister_hotkey(0x10, HotkeyModifiers::CONTROL);
        assert!(host.try_register_hotkey(0xA0, HotkeyModifiers::CONTROL, Box::new(|| {}),));
        assert!(host.try_register_hotkey(0x51, HotkeyModifiers::CONTROL, Box::new(|| {}),));
    }

    #[test]
    fn watch_any_input_supported() {
        let mut host = MockHost::new();
        assert!(!host.watch_supported);
        assert!(host.watch_any_input(Box::new(|| {})).is_none());
        host.watch_supported = true;
        let fired = Arc::new(AtomicBool::new(false));
        let fired2 = fired.clone();
        let watch = host.watch_any_input(Box::new(move || fired2.store(true, Ordering::SeqCst)));
        assert!(watch.is_some());
        // Dropping the watch cancels it like the real backends: the
        // pending callback must NOT fire.
        drop(watch);
        assert!(!host.fire_input_watch());
        assert!(!fired.load(Ordering::SeqCst));
        // A live watch still fires, once.
        let fired3 = fired.clone();
        let watch = host.watch_any_input(Box::new(move || fired3.store(true, Ordering::SeqCst)));
        assert!(watch.is_some());
        assert!(host.fire_input_watch());
        assert!(fired.load(Ordering::SeqCst));
        assert!(!host.fire_input_watch());
    }

    #[test]
    fn press_unregister_other_chord_keeps_pressed_registration() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let host = Arc::new(host);
        // Pressing A unregisters B mid-callback; A must be re-armed
        // (level-triggered) and B must stay gone — the old global-epoch
        // scheme lost A's registration here.
        let h = host.clone();
        assert!(host.try_register_hotkey(
            0x41,
            HotkeyModifiers::NONE,
            Box::new(move || h.unregister_hotkey(0x42, HotkeyModifiers::NONE)),
        ));
        let b_fired = Arc::new(AtomicBool::new(false));
        let bf = b_fired.clone();
        assert!(host.try_register_hotkey(
            0x42,
            HotkeyModifiers::NONE,
            Box::new(move || bf.store(true, Ordering::SeqCst)),
        ));
        assert!(host.press_registered_hotkey(0x41));
        // B was unregistered by A's callback.
        assert!(!host.press_registered_hotkey(0x42));
        assert!(!b_fired.load(Ordering::SeqCst));
        // A survived its own press and fires again.
        assert!(host.press_registered_hotkey(0x41));
    }

    #[test]
    fn same_chord_reregister_during_callback_fails() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let host = Arc::new(host);
        let h = host.clone();
        let reregistered = Arc::new(AtomicBool::new(false));
        let r = reregistered.clone();
        assert!(host.try_register_hotkey(
            0x41,
            HotkeyModifiers::NONE,
            Box::new(move || {
                // Win32: the chord is still held while its callback runs,
                // so RegisterHotKey fails with
                // ERROR_HOTKEY_ALREADY_REGISTERED.
                if h.try_register_hotkey(0x41, HotkeyModifiers::NONE, Box::new(|| {})) {
                    r.store(true, Ordering::SeqCst);
                }
            }),
        ));
        assert!(host.press_registered_hotkey(0x41));
        assert!(!reregistered.load(Ordering::SeqCst));
        // After the press the specified behaviour registration is intact and still
        // level-triggered.
        assert!(host.press_registered_hotkey(0x41));
    }

    #[test]
    fn injection_methods_stamp_last_injected_input() {
        let mut host = MockHost::new();
        host.tick_ms = 1000;
        assert_eq!(host.last_injected_input_ms(), 0);
        host.set_cursor_pos(1, 2);
        assert_eq!(host.last_injected_input_ms(), 1000);
        host.send_key(0x41, KeyboardEventType::KeyDown);
        assert_eq!(host.last_injected_input_ms(), 1000);
        host.send_mouse_button(MouseEventCodes::LeftButtonDown, 0);
        assert_eq!(host.last_injected_input_ms(), 1000);
        // send_keybd_event forwards to send_key -> also stamps.
        host.send_keybd_event(0x42, KeyboardEventType::KeyUp);
        assert_eq!(host.last_injected_input_ms(), 1000);
        // Moving the clock forward ages the stamp out of the grace
        // window (engine compares tick_count - stamp < 100ms).
        host.advance_tick_ms(150);
        assert_eq!(host.tick_count(), 1150);
        assert_eq!(host.last_injected_input_ms(), 1000);
        // A fresh injection re-stamps at the new tick.
        host.set_cursor_pos(3, 4);
        assert_eq!(host.last_injected_input_ms(), 1150);
    }

    #[test]
    fn fullscreen_capture_crops_rect_and_samples_pixels() {
        let mut host = MockHost::new();
        host.capture_is_fullscreen = true;
        // 4x2 full-screen: row0 = red pixels, row1 = green pixels.
        let mut rgb24 = Vec::new();
        for _ in 0..4 {
            rgb24.extend_from_slice(&[255, 0, 0]);
        }
        for _ in 0..4 {
            rgb24.extend_from_slice(&[0, 255, 0]);
        }
        host.capture = Some(ScreenCaptureRgb24 {
            width: 4,
            height: 2,
            rgb24,
        });
        // Sub-rect crop (right/bottom exclusive).
        let cap = host.capture_screen_rgb24(Rect::new(1, 0, 3, 2)).unwrap();
        assert_eq!((cap.width, cap.height), (2, 2));
        assert_eq!(cap.rgb24.len(), 2 * 2 * 3);
        // Out-of-bounds / empty intersection -> None.
        assert!(host
            .capture_screen_rgb24(Rect::new(10, 10, 12, 12))
            .is_none());
        // Negative origin clamps to the capture edge.
        let cap = host.capture_screen_rgb24(Rect::new(-2, -1, 1, 1)).unwrap();
        assert_eq!((cap.width, cap.height), (1, 1));
        // get_pixel_rgb samples the capture (0xRRGGBB), bounds-checked.
        assert_eq!(host.get_pixel_rgb(0, 0), Some(0xFF0000));
        assert_eq!(host.get_pixel_rgb(3, 1), Some(0x00FF00));
        assert_eq!(host.get_pixel_rgb(4, 0), None);
        assert_eq!(host.get_pixel_rgb(-1, 0), None);
        // pixel_rgb override still wins.
        host.pixel_rgb = Some(0x123456);
        assert_eq!(host.get_pixel_rgb(0, 0), Some(0x123456));
    }

    #[test]
    fn scripted_region_capture_returns_verbatim() {
        // Default mode (capture_is_fullscreen = false): the scripted
        // `capture` is returned as-is regardless of rect — the legacy
        // behaviour UI tests depend on.
        let mut host = MockHost::new();
        host.capture = Some(ScreenCaptureRgb24 {
            width: 4,
            height: 4,
            rgb24: vec![9u8; 4 * 4 * 3],
        });
        let cap = host
            .capture_screen_rgb24(Rect::new(10, 10, 14, 14))
            .unwrap();
        assert_eq!((cap.width, cap.height), (4, 4));
        // get_pixel_rgb stays coordinate-blind without the flag.
        assert_eq!(host.get_pixel_rgb(7, 8), None);
        host.pixel_rgb = Some(0x804020);
        assert_eq!(host.get_pixel_rgb(7, 8), Some(0x804020));
    }

    #[test]
    fn clipboard_formats_snapshot_round_trips_text() {
        let mut host = MockHost::new();
        host.clipboard_formats_supported = true;
        host.clipboard_set_text("payload");
        let snap = host.clipboard_snapshot_formats().expect("supported");
        // Mutate, then restore — text round-trips through the snapshot.
        host.clipboard_set_text("changed");
        host.clipboard_restore_formats(snap);
        assert_eq!(host.clipboard_get_text().as_deref(), Some("payload"));
    }

    #[test]
    fn clipboard_formats_snapshot_unreadable_warns_instead_of_clean_restore() {
        // `clipboard_text: None` is this mock's unreadable state
        // (empty-but-readable is `Some("")`, like the shipped
        // backends). An all-formats snapshot taken over it retained
        // nothing, so it must read as partial — the dance then
        // warns once that the previous contents may not come back
        // instead of "restoring" the unreadable state cleanly and
        // silently. The typed text stays: no fallback was retained.
        let mut host = MockHost::new();
        host.clipboard_formats_supported = true;
        assert_eq!(host.clipboard_get_text(), None);
        let mut playback = MockHost::new();
        crate::clipboard::type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.clipboard_get_text().as_deref(), Some("typed"));
        let warnings = host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert!(
            warnings[0].contains("could not snapshot every clipboard format"),
            "warnings {warnings:?}"
        );
    }

    #[test]
    fn clipboard_try_restore_formats_foreign_payload_reports_loss() {
        // A payload this host never produced restores nothing;
        // reporting success would let a caller pass the loss off
        // as a clean restore (the Windows backend reports
        // `false` for the same guard).
        let mut host = MockHost::new();
        host.clipboard_formats_supported = true;
        host.clipboard_set_text("keep");
        assert!(!host.clipboard_try_restore_formats(Box::new(42u32)));
        assert_eq!(host.clipboard_get_text().as_deref(), Some("keep"));
    }

    #[test]
    fn open_url_checked_scripts_failure() {
        let mut host = MockHost::new();
        assert!(host.open_url_checked("https://example.com").is_ok());
        host.open_url_checked_result = Some(Err("no handler".into()));
        assert_eq!(
            host.open_url_checked("https://example.com"),
            Err("no handler".to_string())
        );
        // The attempt is still logged under the open_url name.
        assert_eq!(
            host.call_names()
                .iter()
                .filter(|&&n| n == "open_url")
                .count(),
            2
        );
    }

    #[test]
    fn open_file_checked_scripts_failure() {
        let mut host = MockHost::new();
        assert!(host.open_file_checked("notes.txt", "", false).is_ok());
        host.open_file_checked_result = Some(Err("no handler".into()));
        assert_eq!(
            host.open_file_checked("notes.txt", "", false),
            Err("no handler".to_string())
        );
        assert_eq!(
            host.call_names()
                .iter()
                .filter(|&&n| n == "open_file")
                .count(),
            2
        );
    }

    #[test]
    fn window_info_and_process_names_overrides() {
        let mut host = MockHost::new();
        assert_eq!(host.window_info_by_title("x"), None);
        assert!(host.process_names().is_empty());
        host.window_info_by_title_result = Some((2, Rect::new(1, 2, 3, 4)));
        host.process_names = vec!["notepad".into(), "chrome".into()];
        assert_eq!(
            host.window_info_by_title("x"),
            Some((2, Rect::new(1, 2, 3, 4)))
        );
        assert_eq!(
            host.process_names(),
            vec!["notepad".to_string(), "chrome".to_string()]
        );
    }

    #[test]
    fn run_on_ui_thread_executes_inline() {
        let host = MockHost::new();
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = ran.clone();
        host.run_on_ui_thread(Box::new(move || ran2.store(true, Ordering::SeqCst)));
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(host.call_names(), vec!["run_on_ui_thread"]);
    }
}
