//! macOS backend: `PlatformHost` implemented on top of
//! CoreGraphics (`CGEvent` injection/taps, `CGWindowList` via xcap),
//! `xcap` screen capture, `arboard` clipboard and a `CGEventTap`-based
//! hotkey manager (`input.rs` — the `global-hotkey` crate was dropped,
//! see internal notes H17).
//!
//! Port of the specification / the specification. All input injection goes
//! through `CGEventPost` on the HID event tap and is therefore safe to
//! call from the playback worker thread — unlike enigo, which SIGTRAPs
//! off the main thread (docs/spike-input-screen.md B1). No UI-thread
//! dispatcher is required.
//!
//! ## Required macOS permissions (System Settings → Privacy & Security)
//!
//! - **Accessibility** — `CGEventPost` injection, `CGEventTap` listeners
//!   (hotkeys via the `MacHotkeyManager` tap, `watch_any_input`,
//!   `MacInputRecorder`).
//! - **Input Monitoring** — may additionally be prompted for `CGEventTap`
//!   listeners on newer macOS.
//! - **Screen Recording** — `xcap`/`CGWindowListCreateImage` capture;
//!   without it captures return wallpaper-only images.
//!
//! Check helpers: [`permissions::preflight_*`] / [`permissions::request_*`].

mod input;
pub(crate) mod process;
mod recorder;
mod window_list;

pub use recorder::{
    MacInputRecorder, RecordedInputEvent, RecordedMouseButton, MACOS_SCROLL_UNITS_PER_NOTCH,
};

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arboard::Clipboard;
use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
use core_graphics::color_space::CGColorSpace;
use core_graphics::context::CGContext;
use core_graphics::display::CGDisplay;
use core_graphics::event::EventField;
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use core_graphics::window::{
    kCGNullWindowID, kCGWindowImageNominalResolution, kCGWindowListOptionOnScreenOnly,
};
use xcap::Monitor;

use crate::backends::pixel_rgb_from_located_capture;
use crate::command::{fold_case_simple, like, window_exists_in_titles_warned};
use crate::host::{
    bounded_warning_line, warning_line, ClipboardTextRead, InputWatch, PlatformHost, ScreenCapture,
    ScreenCaptureRgb24, WarningClaim, WarningGate,
};
use crate::primitives::{
    canonical_hotkey_vk, HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect,
};

/// Millisecond tick count — monotonic like `GetTickCount64`, NOT the
/// unix-epoch default. The audit flagged epoch-based ticks going
/// backwards on clock adjustments; only deltas are meaningful.
fn tick_ms() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as i64
}

/// One registered global hotkey — implementation of `MacHotkeyManager.Hotkey`
///. The callback is shared so the event-tap thread
/// can invoke it while `try_register_hotkey`/`unregister_*` mutate the
/// list from the UI thread.
struct HotkeyEntry {
    vk: i32,
    mods: HotkeyModifiers,
    callback: Arc<Mutex<Box<dyn FnMut() + Send>>>,
}

/// macOS `PlatformHost` (implementation of `MacOSBackend.Register`).
///
/// `PlatformHost` methods all take `&self` and the engine shares the host
/// via `Arc` between the playback worker and the mouse-poll thread, so the
/// mutable pieces live behind `Mutex`/atomics (the specified `Host` bag is a
/// static delegate set with no locks).
pub struct MacosHost {
    /// Tick count of the last event WE injected (pause-on-mouse poller).
    last_injected_input_ms: AtomicI64,
    /// Held-button + multi-click state for injected mouse events —
    /// decides dragged-vs-moved motion events and the click state
    /// stamped on each down/up (see `backends::macos_pure`).
    mouse_tracker: Mutex<crate::backends::macos_pure::MacMouseTracker>,
    /// The active `CGEventTap` created lazily by the first hotkey
    /// registration (`MacHotkeyManager._tap`).
    hotkey_tap: Mutex<Option<input::InputTap>>,
    /// Serializes the hotkey tap's check+spawn AND `unregister_hotkeys`'
    /// clear+take+re-ensure phases — the specified `MacHotkeyManager` holds
    /// `_lock` across `TryRegister`/`UnregisterAll`, so concurrent
    /// registrations can't spawn duplicate taps or race a tap teardown.
    /// NEVER held across `InputTap::drop`'s `join()`: a hotkey callback
    /// running on the tap thread can reach `try_register_hotkey` ->
    /// this mutex, so joiner<->tap-thread would deadlock.
    hotkey_tap_init: Mutex<()>,
    /// Generation of the live hotkey tap — bumped on every spawn and on
    /// `unregister_hotkeys`. A tap whose captured generation no longer
    /// matches is mid-teardown (its `InputTap` is being joined off the
    /// mutex) and must neither fire nor swallow events; the replacement
    /// tap owns the chords. Shared with the tap callbacks.
    hotkey_tap_gen: Arc<AtomicU64>,
    /// Registered hotkeys, in registration order — `List<Hotkey>`;
    /// first match wins on keyDown.
    hotkeys: Arc<Mutex<Vec<HotkeyEntry>>>,
    /// Live keep-awake power assertion (see [`KeepAwakeState`]).
    keep_awake: Mutex<KeepAwakeState>,
    /// Degradation warnings queued for the GUI
    /// (`take_backend_warnings`), deduplicated by kind+subject
    /// and dialog-capped — stderr alone is invisible in the
    /// GUI app.
    backend_warnings: Mutex<Vec<String>>,
    warning_gate: Mutex<WarningGate>,
}

/// Refcounted `IOPMAssertion` (`PreventUserIdleDisplaySleep`):
/// while held, the display does not dim/sleep and the screensaver
/// does not engage, so a long DELAY/WAIT cannot strand the macro
/// behind a lock screen. Explicit sleep/shutdown/logoff are not
/// blocked by an idle assertion.
#[derive(Default)]
struct KeepAwakeState {
    count: u32,
    assertion: Option<u32>,
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: core_foundation::string::CFStringRef,
        assertion_level: u32,
        assertion_name: core_foundation::string::CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

impl KeepAwakeState {
    /// Acquire on the 0->1 transition. Returns `true` when the
    /// power assertion is actually held.
    fn acquire(&mut self) -> bool {
        self.count += 1;
        if self.count > 1 {
            return self.assertion.is_some();
        }
        use core_foundation::base::TCFType;
        use core_foundation::string::CFString;
        let kind = CFString::new("PreventUserIdleDisplaySleep");
        let name = CFString::new("OpenMacroRecorder macro playback");
        let mut id: u32 = 0;
        // SAFETY: both CFStrings outlive the call; `id` is a valid
        // out-pointer. kIOPMAssertionLevelOn = 255.
        let rc = unsafe {
            IOPMAssertionCreateWithName(
                kind.as_concrete_TypeRef(),
                255,
                name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        if rc == 0 {
            self.assertion = Some(id);
        }
        self.assertion.is_some()
    }

    /// Release on the 1->0 transition; extra releases are no-ops.
    /// Returns `false` only when releasing a held assertion
    /// failed (it then leaks until process exit).
    fn release(&mut self) -> bool {
        if self.count == 0 {
            return true;
        }
        self.count -= 1;
        if self.count == 0 {
            if let Some(id) = self.assertion.take() {
                // SAFETY: id came from a successful create above and
                // is released exactly once (taken).
                let rc = unsafe { IOPMAssertionRelease(id) };
                return rc == 0;
            }
        }
        true
    }
}

impl MacosHost {
    pub fn new() -> Self {
        Self {
            last_injected_input_ms: AtomicI64::new(0),
            mouse_tracker: Mutex::new(crate::backends::macos_pure::MacMouseTracker::new()),
            hotkey_tap: Mutex::new(None),
            hotkey_tap_init: Mutex::new(()),
            hotkey_tap_gen: Arc::new(AtomicU64::new(0)),
            hotkeys: Arc::new(Mutex::new(Vec::new())),
            keep_awake: Mutex::new(KeepAwakeState::default()),
            backend_warnings: Mutex::new(Vec::new()),
            warning_gate: Mutex::new(WarningGate::default()),
        }
    }

    /// Whether posted synthetic input will actually be
    /// delivered; queues the warn-once GUI warning when it will
    /// not. Checked per injection attempt (never cached): the
    /// user may grant Accessibility while the app runs, and a
    /// cached denial would keep reporting every release as
    /// failed — and the held-input cleanup retrying it — for
    /// the rest of the process.
    fn post_event_access(&self) -> bool {
        let access = permissions::preflight_post_event_access();
        match crate::backends::macos_pure::post_event_access_warning(access) {
            Some((key, msg)) => self.queue_backend_warning(key, msg.to_string()),
            // Permission granted (possibly while the app runs):
            // a later revocation warns again instead of staying
            // latched for the host's lifetime.
            None => self.forget_backend_warning_key("macos-post-event-access-denied"),
        }
        access
    }

    /// C6 improvement: union of ALL active displays as an absolute rect
    /// `(left, top, right, bottom)` — right/bottom EXCLUSIVE — in global
    /// screen coords (bead open-recorder-rs-0uv). `left`/`top` can be
    /// NEGATIVE (displays left of / above the primary); `right`/`bottom`
    /// are what [`screen_width`](PlatformHost::screen_width) /
    /// `screen_height` report. `None` when enumeration fails or yields
    /// an empty union — callers fall back to the main display.
    fn screen_union_rect(&self) -> Option<(i64, i64, i64, i64)> {
        let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
        for m in Monitor::all().ok()? {
            let (Ok(mx), Ok(my), Ok(mw), Ok(mh)) = (m.x(), m.y(), m.width(), m.height()) else {
                continue;
            };
            let (mx, my) = (mx as i64, my as i64);
            let (mw, mh) = (mw as i64, mh as i64);
            x0 = x0.min(mx);
            y0 = y0.min(my);
            x1 = x1.max(mx + mw);
            y1 = y1.max(my + mh);
        }
        (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
    }

    /// Per-display rects for dead-zone masking. A display whose
    /// geometry query fails makes the list partial — masking with
    /// it would hide that display's real pixels — so any failure
    /// reports unknown (`None`) instead.
    fn monitor_rect_list(&self) -> Option<Vec<Rect>> {
        let mut rects = Vec::new();
        for m in Monitor::all().ok()? {
            let (Ok(mx), Ok(my), Ok(mw), Ok(mh)) = (m.x(), m.y(), m.width(), m.height()) else {
                return None;
            };
            if mw == 0 || mh == 0 {
                return None;
            }
            rects.push(Rect::new(
                mx,
                my,
                mx.saturating_add(mw as i32),
                my.saturating_add(mh as i32),
            ));
        }
        (!rects.is_empty()).then_some(rects)
    }

    /// Right/bottom edges of [`screen_union_rect`](Self::screen_union_rect)
    /// for the `screen_width`/`screen_height` clamp-bound accessors.
    /// A union lying entirely at negative coordinates (e.g. lid-closed
    /// MacBook with only a left-positioned external active) would report
    /// a non-positive "size" while capture still works — fall back to
    /// the main display dims instead. `screen_bounds` does NOT apply
    /// this guard: a negative-origin union is a perfectly valid search
    /// rect once the origin is carried through.
    fn screen_union_edges(&self) -> Option<(i64, i64)> {
        let (_, _, x1, y1) = self.screen_union_rect()?;
        (x1 > 0 && y1 > 0).then_some((x1, y1))
    }

    /// `Screen.PrimaryScreen.Bounds` — the main display's own
    /// width/height, NOT the monitor union (window centering and strip
    /// placement must match the primary-only semantics).
    fn primary_display_size(&self) -> (i32, i32) {
        let b = CGDisplay::main().bounds();
        (b.size.width as i32, b.size.height as i32)
    }

    fn stamp_injected(&self) {
        self.last_injected_input_ms
            .store(tick_ms(), Ordering::Relaxed);
    }

    /// `MacHotkeyManager.EnsureTap` — create the active keyDown tap once.
    /// On failure the specified clears `_hotkeys` and reports false.
    ///
    /// The caller MUST hold `hotkey_tap_init` — both call sites
    /// (`try_register_hotkey`, `unregister_hotkeys` phase 2) hold it
    /// across the whole check+spawn so the tap slot can't be taken or
    /// re-ensured mid-spawn.
    fn ensure_hotkey_tap(&self) -> bool {
        if self
            .hotkey_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return true;
        }
        let entries = Arc::clone(&self.hotkeys);
        let gen_counter = Arc::clone(&self.hotkey_tap_gen);
        // VKs of aux-control presses this tap swallowed, so the
        // matching release is swallowed too (an orphan release
        // reaching the system could still toggle media playback)
        // even if the chord's modifiers were let go first.
        let swallowed_aux = Arc::new(Mutex::new(std::collections::HashSet::new()));
        // Fresh generation per tap: a predecessor still draining its
        // `join()` sees a stale gen in `hotkey_tap_event` and goes inert.
        let gen = gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let tap = input::spawn_hotkey_tap(move |etype, event| {
            Self::hotkey_tap_event(&entries, &gen_counter, gen, &swallowed_aux, etype, event)
        });
        match tap {
            Ok(t) => {
                *self.hotkey_tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
                true
            }
            Err(_) => {
                self.hotkeys
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                false
            }
        }
    }

    /// Hotkey dispatch for one tap event: match
    /// `(current & h.Mods) == h.Mods` (required-modifier SUBSET, extras
    /// allowed) plus `h.Vk == vk`; fire the callback and swallow.
    /// Among several matches the most specific chord wins
    /// ([`crate::backends::macos_pure::pick_hotkey_match`]) so a
    /// subset chord registered earlier cannot shadow a fuller one.
    /// Returns true when the event was consumed.
    ///
    /// Volume/media keys arrive as aux-control system-defined
    /// events, not keyDown: a press matching a chord fires and is
    /// swallowed (so the volume/media action does not also happen,
    /// like a swallowed keyDown), its release is swallowed without
    /// firing, and an unmatched press passes through untouched so
    /// the key keeps its system action. Held-key repeats fire
    /// again, like repeated keyDowns.
    fn hotkey_tap_event(
        entries: &Arc<Mutex<Vec<HotkeyEntry>>>,
        gen_counter: &AtomicU64,
        gen: u64,
        swallowed_aux: &Mutex<std::collections::HashSet<i32>>,
        etype: core_graphics::event::CGEventType,
        event: &core_graphics::event::CGEvent,
    ) -> bool {
        // Stale tap: `unregister_hotkeys` already took this `InputTap`
        // and bumped the generation, but the listener thread can still
        // be inside a callback while `join()` drains. It must neither
        // fire a (possibly re-registered) chord nor swallow the event —
        // the replacement tap owns hotkey dispatch now.
        if gen_counter.load(Ordering::SeqCst) != gen {
            return false;
        }
        let vk = if etype as u32 == input::SYSDEFINED_EVENT_TYPE {
            let Some(aux) = input::aux_control_key(event) else {
                return false;
            };
            let Some(vk) = aux.vk else {
                return false;
            };
            if !aux.down {
                // Swallow only the release of a press this tap
                // consumed; a release whose press passed through
                // (or predates registration) passes too.
                return swallowed_aux
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&vk);
            }
            vk
        } else {
            let keycode = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            // `as u16` would alias keycodes >= 65536 onto valid ones; real
            // HID keycodes are small but reject out-of-range explicitly.
            let Ok(keycode) = u16::try_from(keycode) else {
                return false;
            };
            let Some(vk) = input::mac_keycode_to_vk(keycode) else {
                return false;
            };
            vk
        };
        let current = input::flags_to_hotkey_modifiers(event.get_flags());
        let callback = {
            // Poison-tolerant like every other lock in this file — a
            // panicking callback must not wedge hotkey dispatch.
            let list = entries.lock().unwrap_or_else(|e| e.into_inner());
            crate::backends::macos_pure::pick_hotkey_match(
                list.iter().map(|h| (h.vk, h.mods)),
                vk,
                current,
            )
            .map(|idx| Arc::clone(&list[idx].callback))
        };
        let Some(callback) = callback else {
            return false;
        };
        if etype as u32 == input::SYSDEFINED_EVENT_TYPE {
            // Remember the consumed press so its release is
            // swallowed too (see the aux arm above).
            swallowed_aux
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(vk);
        }
        // Recover a poisoned guard so a panicking callback can't
        // permanently swallow this hotkey (the event tap keeps
        // returning `true`).
        let mut cb = callback.lock().unwrap_or_else(|e| e.into_inner());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
        true
    }
}

impl Default for MacosHost {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformHost for MacosHost {
    // ---- cursor / mouse ----

    fn set_cursor_pos(&self, x: i32, y: i32) {
        self.stamp_injected();
        // Warp first so the cursor lands even where posting events
        // is not permitted, then post the motion event a warp never
        // generates: plain moved for hover, dragged while a button
        // is held — without it a recorded drag shows apps only the
        // down/up endpoints and selection/drag-and-drop never starts.
        // A failed warp leaves the physical cursor behind while
        // the motion event below reports the target point — the
        // next button event posts at the queried (old) position
        // and clicks the wrong spot, silently. Warn once.
        match crate::backends::macos_pure::mouse_warp_warning(input::warp_cursor(x, y)) {
            Some((key, msg)) => self.queue_backend_warning(key, msg.to_string()),
            None => self.forget_backend_warning_key("macos-mouse-warp-failed"),
        }
        // The warp lands without post-event permission, but the
        // motion event does not; surface a denied permission
        // here too so a move-only macro is not silent either
        // (same warn-once key as the key/button arms).
        self.post_event_access();
        let (kind, click_state) = self
            .mouse_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .move_event();
        // The warp already landed the cursor, but a failed motion
        // post means hover/drag never reaches the target app —
        // warn once like the mouse-button/key arms instead of
        // discarding the result.
        match crate::backends::macos_pure::mouse_move_post_warning(input::post_mouse_move(
            x,
            y,
            kind,
            click_state,
        )) {
            Some((key, msg)) => self.queue_backend_warning(key, msg.to_string()),
            None => self.forget_backend_warning_key("macos-mouse-move-post-failed"),
        }
    }

    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        input::cursor_pos()
    }

    fn send_mouse_button(&self, code: MouseEventCodes, delta: i32) {
        let _ = self.send_mouse_button_checked(code, delta);
    }
    fn send_mouse_button_checked(&self, code: MouseEventCodes, delta: i32) -> bool {
        self.stamp_injected();
        // A CGEvent mouse event must carry a point, and there is
        // no "at the current cursor" form to post without one.
        // When the cursor query fails there is no safe point to
        // post at: the old (0, 0) fallback anchored the
        // click-state tracker at the screen corner (a phantom
        // held button turning later moves into drags) while the
        // event itself was silently dropped by a second failed
        // query inside the poster. Skip the event and queue a
        // one-time warning instead —
        // the same degradation the relative-move arm chose. A
        // skipped release leaves the tracker held, matching the
        // still-held button in the target app; the stop cleanup
        // retries the release.
        let Some((x, y)) = input::cursor_pos() else {
            self.queue_backend_warning(
                "macos-mouse-cursor-unknown",
                "Mouse button event skipped: the cursor position \
                 could not be queried, so the event has no point \
                 to post at"
                    .to_string(),
            );
            // Nothing landed: the held-input cleanup keeps the
            // entry and retries instead of believing the button
            // was released.
            return false;
        };
        self.forget_backend_warning_key("macos-mouse-cursor-unknown");
        // Track the transition before posting so the event carries
        // its click state (double/triple-click chaining) and later
        // moves know a button is held. Position is the current
        // cursor — the engine positions before every button event.
        // Snapshot first: if posting fails, roll the tracker back
        // so a press that never landed does not turn later moves
        // into drags or anchor multi-click chaining.
        let (saved, noted, click_state) = {
            let mut tracker = self.mouse_tracker.lock().unwrap_or_else(|e| e.into_inner());
            let saved = *tracker;
            let click_state = tracker.note_button(code, x, y, tick_ms());
            (saved, *tracker, click_state)
        };
        let posted = input::post_mouse_button(code, delta, click_state, (x, y));
        // Creation succeeding is not delivery: without post-event
        // (Accessibility) permission the OS silently drops the
        // posted event, so a denied permission is the same
        // not-landed failure as a creation error — warn once
        // (inside `post_event_access`), roll the tracker back
        // and report `false` so the held-input cleanup keeps
        // the entry and retries the release.
        let access = self.post_event_access();
        if !crate::backends::macos_pure::injection_checked_result(access, posted) {
            let mut tracker = self.mouse_tracker.lock().unwrap_or_else(|e| e.into_inner());
            // Restore only if nothing else noted a transition in
            // between (injection is single-threaded in practice,
            // but a concurrent note must not be clobbered).
            if *tracker == noted {
                *tracker = saved;
            }
            drop(tracker);
            if !posted {
                self.queue_backend_warning(
                    "macos-mouse-post-failed",
                    "Mouse button event could not be posted (event \
                     creation failed); the click was skipped"
                        .to_string(),
                );
            }
            return false;
        }
        self.forget_backend_warning_key("macos-mouse-post-failed");
        true
    }

    /// `MouseButtonsSwapped = false` on macOS.
    fn mouse_buttons_swapped(&self) -> bool {
        false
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
        self.stamp_injected();
        let posted = input::post_key(vk, event);
        // Mapped = a keycode or a media-key (aux-control) mapping
        // exists, so an event creation was actually attempted.
        let mapped =
            input::vk_to_nx_keytype(vk).is_some() || input::vk_to_mac_keycode(vk).is_some();
        if let Some((key, msg)) =
            crate::backends::macos_pure::key_post_failure_warning(vk, mapped, posted)
        {
            // The key never landed, but playback carried on as if
            // it had — the same silent drop the mouse-button arm
            // already warns about. Warn once per key and cause
            // (unmapped vs event-creation failure are separate
            // kinds, dialog-capped), not per press in a loop.
            self.queue_backend_warning(&key, msg);
            if mapped {
                // A real injection was attempted and failed; a
                // denied post-event permission is a separate
                // cause with its own warn-once key, so surface it
                // too instead of letting this failure defer it —
                // the mouse-button arm reports both. An unmapped
                // key attempted nothing, so permission is not
                // reported on its behalf.
                self.post_event_access();
            }
            // An unmapped VK could never have landed its press
            // either — vacuous success, nothing to retry. A
            // mapped key whose event could not be created is a
            // real failure the held-input cleanup must retry.
            return !mapped;
        }
        // Posted is not delivered: without post-event
        // (Accessibility) permission the OS silently drops the
        // event while creation succeeds. Warn once (inside
        // `post_event_access`) and report the release as not
        // landed so the held-input cleanup keeps the entry and
        // retries instead of believing the key was let go.
        // `send_keybd_event_checked` routes here, so the
        // clipboard chord gets the same verdict.
        // The event creation landed for this key: a later
        // creation failure warns again instead of staying
        // latched. (The unmapped-key latch is deterministic per
        // VK and deliberately never re-arms.)
        self.forget_backend_warning_key(&format!("macos-key-post-failed:{vk}"));
        crate::backends::macos_pure::injection_checked_result(self.post_event_access(), posted)
    }

    /// macOS paste chord is Cmd+V, not Ctrl+V: VK_LWIN maps to
    /// kVK_Command (see `input::vk_to_mac_keycode`).
    fn shortcut_modifier_vk(&self) -> i32 {
        0x5B // VK_LWIN
    }

    /// `MacHotkeyManager.TryRegister` — accepts ANY vk (dead keys and
    /// unmapped VKs register fine; they just never match a real
    /// keycode). Registering a chord that is ALREADY HELD fails like
    /// Win32 `RegisterHotKey` error 1409 — first-wins, so a later
    /// caller (e.g. a WAIT FOR USER abort chord) cannot steal a live
    /// registration while its owner's bookkeeping still claims it
    /// armed. The `MacHotkeyManager.TryRegister` had last-wins
    /// RemoveAll+Add replace semantics; this implementation deliberately diverges
    /// here because every caller already implements the 1409 contract
    /// (`rearm_playback_chord` unregisters stale tracked chords first,
    /// `commands_wait`/`register_entry_at`/`register_hotkey_inner` all
    /// gate on their own `Registered` flags and treat `false` as
    /// "chord taken"). Returns false on a held chord or when the tap
    /// itself cannot be created (missing Accessibility/Input Monitoring
    /// permission).
    fn try_register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        // Stray stored modifier bits arm identically to the
        // canonical chord on every backend; bookkeeping must
        // use that form or duplicates slip past the check.
        let mods = mods.canonical();
        // Hold `hotkey_tap_init` across the WHOLE check+ensure+push —
        // `TryRegister` holds `_lock` for the same span, and it is
        // what makes the "hotkeys non-empty => live tap" invariant
        // atomic against `unregister_hotkeys`' two phases (a push can
        // never slip between its take and its post-join re-ensure
        // unobserved). The spawn inside can block ~5 s on tap failure;
        // the init mutex (not `hotkey_tap`) carries the serialization.
        let _init = self
            .hotkey_tap_init
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let list = self.hotkeys.lock().unwrap_or_else(|e| e.into_inner());
            // Alias VK spellings map to the same keycode: compare
            // the effective chord or both spellings arm and a press
            // dispatches whichever entry matches first.
            if list
                .iter()
                .any(|h| canonical_hotkey_vk(h.vk) == canonical_hotkey_vk(vk) && h.mods == mods)
            {
                return false;
            }
        }
        // Ensure the tap BEFORE pushing: on tap-creation failure nothing
        // is added, so `hotkeys` can never claim a registration that has
        // no live tap behind it (every caller keys its `Registered`/
        // `armed` bookkeeping off this bool). `ensure_hotkey_tap`'s own
        // failure path still clears the vec defensively — the invariant
        // "tap is None => vec is empty" makes that a no-op in practice.
        if !self.ensure_hotkey_tap() {
            return false;
        }
        let mut list = self.hotkeys.lock().unwrap_or_else(|e| e.into_inner());
        // Re-check under the lock: a concurrent registration of the same
        // chord may have landed while `ensure_hotkey_tap` ran.
        if list
            .iter()
            .any(|h| canonical_hotkey_vk(h.vk) == canonical_hotkey_vk(vk) && h.mods == mods)
        {
            return false;
        }
        list.push(HotkeyEntry {
            vk,
            mods,
            callback: Arc::new(Mutex::new(on_press)),
        });
        true
    }

    /// `MacHotkeyManager.Unregister` — remove every entry with this
    /// `(vk, mods)`; the tap stays alive while other hotkeys remain.
    fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
        let mods = mods.canonical();
        // Effective-chord match, mirroring the register duplicate
        // check: an alias spelling of the armed chord unregisters
        // it instead of leaving the entry squatting the chord.
        self.hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|h| !(canonical_hotkey_vk(h.vk) == canonical_hotkey_vk(vk) && h.mods == mods));
    }

    /// `MacHotkeyManager.UnregisterAll` — clear the list AND dispose the
    /// tap (`_tap?.Dispose(); _tap = null`).
    fn unregister_hotkeys(&self) {
        let old = {
            // Phase 1 — serialized against `try_register_hotkey`'s
            // check+ensure+push via `hotkey_tap_init`: bump the tap
            // generation (the outgoing tap goes inert immediately even
            // while its thread is still inside a callback), clear the
            // chord list and take the tap slot. The init guard is
            // deliberately NOT held across `drop(old)` below:
            // `InputTap::drop` joins the listener thread, and a hotkey
            // callback running ON that thread can reach
            // `try_register_hotkey` -> `hotkey_tap_init`, so holding it
            // across `join()` would deadlock joiner<->tap-thread.
            let _init = self
                .hotkey_tap_init
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.hotkey_tap_gen.fetch_add(1, Ordering::SeqCst);
            self.hotkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.hotkey_tap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };
        // Take-then-drop OUTSIDE every mutex: `InputTap::drop` joins the
        // tap thread, whose callbacks reach `hotkeys` (and transitively
        // `hotkey_tap_init` via chord re-registration) — holding either
        // across `join()` deadlocks.
        drop(old);
        // Phase 2 — a `try_register_hotkey` that observed the old tap as
        // live may have pushed onto `hotkeys` during the join window.
        // Restore the invariant "hotkeys non-empty => a live tap
        // exists": re-check under `hotkey_tap_init`, which also
        // serializes against the push inside `try_register_hotkey`, so
        // the is_empty check and the spawn can't be split by a
        // registration.
        let _init = self
            .hotkey_tap_init
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            self.ensure_hotkey_tap();
        }
    }

    /// Watch for any user input; fires once on the first event. Backed by
    /// a `CGEventTap` listener thread (RAII — dropping the returned guard
    /// stops the tap).
    fn watch_any_input(&self, on_input: Box<dyn FnMut() + Send>) -> Option<Box<dyn InputWatch>> {
        let mut on_input = Some(on_input);
        let tap = input::spawn_event_tap(input::all_input_event_types(), move |etype, event| {
            // System-defined events are in the mask for the
            // aux-control buttons (a volume/media press is user
            // input and must wake the watch); other subtypes are
            // system traffic, not input, and must not.
            if etype as u32 == input::SYSDEFINED_EVENT_TYPE
                && input::aux_control_key(event).is_none()
            {
                return true;
            }
            if let Some(mut cb) = on_input.take() {
                cb();
                false // stop after the first event
            } else {
                true
            }
        })
        .ok()?;
        Some(Box::new(tap))
    }

    // ---- clipboard (text) ----

    fn clipboard_get_text(&self) -> Option<String> {
        // Empty/non-text pasteboard (`ContentNotAvailable`) reads
        // as `Some("")`, so a snapshot restores the empty state.
        // Any other failure (no pasteboard backend, occupied,
        // undecodable text) is a failed read (`None`), not empty
        // text: folding it into `Some("")` made a snapshot
        // silently restore "" over contents it never retained.
        let mut cb = Clipboard::new().ok()?;
        match cb.get_text() {
            Ok(text) => Some(text),
            Err(arboard::Error::ContentNotAvailable) => Some(String::new()),
            Err(_) => None,
        }
    }

    fn clipboard_get_text_capped(&self, max_bytes: usize) -> ClipboardTextRead {
        // Bounded counterpart of the arboard read above, which
        // converts the whole pasteboard string to a `String`
        // before any cap can apply. `NSPasteboard` has no size
        // query that avoids fetching the data, so `dataForType`
        // still materializes one `NSData` in this process; its
        // length is checked before any `String` is built, which
        // refuses an oversize pasteboard without the second full
        // copy (NSString + String) the uncapped read makes. The
        // first item carrying string data wins, like the uncapped
        // reader; no item advertising the string type is
        // empty-but-readable `Some("")`, while an item that
        // advertises it but yields no/invalid data is a failed
        // read (`Text(None)`) — contents exist that a snapshot
        // could not retain, and must not pass as empty.
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = NSPasteboard::generalPasteboard();
            let Some(items) = pasteboard.pasteboardItems() else {
                return ClipboardTextRead::Text(Some(String::new()));
            };
            // SAFETY: framework constant, valid for the process
            // lifetime.
            let string_type = unsafe { NSPasteboardTypeString };
            let mut unreadable = false;
            for item in items.iter() {
                let Some(data) = item.dataForType(string_type) else {
                    // No data: only a failure when the item
                    // advertised the string type (promised data
                    // that never materialized); a non-text item
                    // simply has nothing to read.
                    if item.types().iter().any(|t| t.isEqualToString(string_type)) {
                        unreadable = true;
                    }
                    continue;
                };
                if data.len() > max_bytes {
                    return ClipboardTextRead::TooLarge;
                }
                // SAFETY: the data is not mutated while the slice
                // is alive; it is only read for the decode below.
                let bytes = unsafe { data.as_bytes_unchecked() };
                match crate::backends::macos_pure::pasteboard_utf8_text_capped(bytes, max_bytes) {
                    // Invalid UTF-8: try the next item like the
                    // uncapped reader, but remember text existed
                    // that could not be retained.
                    ClipboardTextRead::Text(None) => unreadable = true,
                    read => return read,
                }
            }
            if unreadable {
                ClipboardTextRead::Text(None)
            } else {
                ClipboardTextRead::Text(Some(String::new()))
            }
        })
    }

    fn clipboard_set_text(&self, text: &str) {
        let _ = self.clipboard_try_set_text(text);
    }

    /// `Clipboard.SetDataObject` attempt: `false` only when the pasteboard
    /// write itself failed (arboard `Err`) — the engine retries those
    /// 20×150 ms like the desktop UI' `OleSetClipboard` loop. macOS has no
    /// `GetOpenClipboardWindow` contention gate, so
    /// `clipboard_wait_for_free` keeps the `true` default.
    fn clipboard_try_set_text(&self, text: &str) -> bool {
        Clipboard::new()
            .and_then(|mut cb| cb.set_text(text.to_string()))
            .is_ok()
    }

    /// Clearing is setting the empty text.
    fn clipboard_clear(&self) {
        self.clipboard_set_text("");
    }

    /// `false` when the pasteboard write itself failed — CLEAR
    /// CLIPBOARD warns instead of failing silently.
    fn clipboard_try_clear(&self) -> bool {
        self.clipboard_try_set_text("")
    }

    /// `false` when the pasteboard write itself failed — the TYPE
    /// TEXT dance warns that the previous contents may be lost
    /// instead of failing silently.
    fn clipboard_try_restore_text(&self, text: &str) -> bool {
        self.clipboard_try_set_text(text)
    }

    /// `NSPasteboard.changeCount`: the pasteboard server bumps
    /// it on every contents change, whoever made it and
    /// whatever the types, so the TYPE TEXT dance can tell a
    /// same-text or rich-format re-copy from its own writes
    /// (it re-baselines after those). A negative count is not
    /// a real counter value, so it maps to `None` — no
    /// evidence — like the trait's unsupported backends.
    fn clipboard_change_counter(&self) -> Option<u64> {
        use objc2_app_kit::NSPasteboard;
        objc2::rc::autoreleasepool(|_| {
            u64::try_from(NSPasteboard::generalPasteboard().changeCount()).ok()
        })
    }
    /// Non-text pasteboard content (image/rich/file types) a
    /// text-only snapshot cannot retain, so the TYPE TEXT
    /// dance warns instead of silently restoring the text
    /// channel over it. No items is positively empty.
    fn clipboard_has_non_text_content(&self) -> Option<bool> {
        use objc2_app_kit::NSPasteboard;
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = NSPasteboard::generalPasteboard();
            let Some(items) = pasteboard.pasteboardItems() else {
                return Some(false);
            };
            Some(items.iter().any(|item| {
                item.types().iter().any(|t| {
                    crate::backends::macos_pure::pasteboard_type_is_non_text_content(&t.to_string())
                })
            }))
        })
    }
    // clipboard_snapshot_formats / restore stay `None` — text-only, like
    // the specified backend (pbcopy/pbpaste can't round-trip arbitrary types).

    // ---- screen ----

    fn screen_width(&self) -> i32 {
        self.screen_union_edges()
            .map(|(x1, _)| x1 as i32)
            .unwrap_or_else(|| self.primary_display_size().0)
    }

    fn screen_height(&self) -> i32 {
        self.screen_union_edges()
            .map(|(_, y1)| y1 as i32)
            .unwrap_or_else(|| self.primary_display_size().1)
    }

    fn primary_screen_width(&self) -> i32 {
        self.primary_display_size().0
    }

    fn primary_screen_height(&self) -> i32 {
        self.primary_display_size().1
    }

    /// `PlatformHost::screen_bounds` — the FULL monitor-union rect,
    /// including a possibly-negative origin (bead open-recorder-rs-0uv).
    /// This is what makes displays left of / above the primary
    /// reachable by FIND PIXEL / IF PIXEL clamps, the FIND IMAGE /
    /// IF IMAGE default regions and cursor parking — the C6 union
    /// improvement completed (internal notes BJ3 residual). Falls back to
    /// the main display bounds (origin included) when enumeration
    /// fails, mirroring [`capture_screen_rgb24_located`].
    fn screen_bounds(&self) -> Rect {
        if let Some((x0, y0, x1, y1)) = self.screen_union_rect() {
            return Rect::new(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
        }
        let b = CGDisplay::main().bounds();
        Rect::new(
            b.origin.x as i32,
            b.origin.y as i32,
            (b.origin.x + b.size.width) as i32,
            (b.origin.y + b.size.height) as i32,
        )
    }

    fn monitor_rects(&self) -> Option<Vec<Rect>> {
        self.monitor_rect_list()
    }

    /// Capture `rect` (global points, exclusive right/bottom) to RGB24 —
    /// a implementation of cross-platform design `MacOSBackend.CaptureRegion`: one
    /// `CGWindowListCreateImage` call with `kCGWindowListOptionOnScreenOnly`
    /// over the global rect, drawn into an RGBA bitmap context.
    ///
    /// Divergence: the specified clamps to the MAIN display bounds; this implementation
    /// clamps to the union of all active monitors instead (the internal notes
    /// C6 improvement — `CGWindowListCreateImage` handles multi-monitor
    /// rects natively).
    ///
    /// Pixel dims are POINT dims: `kCGWindowImageNominalResolution`
    /// requests nominal (point) resolution instead of the Retina native
    /// backing, and the draw below targets a point-sized context anyway,
    /// so `width`/`height` always equal the clamped point rect. This
    /// deliberately diverges from the cross-platform design C# backend, which returns
    /// raw native pixels and is mis-scaled on Retina displays.
    /// Inverted rects yield `None` (checked before AND after the
    /// monitor-union clamp below), and the clamp bounds the allocation
    /// to real monitor extents — a crafted huge SEARCH AREA cannot
    /// inflate `w*h` the way an unclamped path could, so unlike the
    /// Windows capture there is no explicit pixel ceiling here.
    ///
    /// The located variant reports the CLAMPED `(left, top)` as the
    /// capture origin (bead open-recorder-rs-74h): for a region only
    /// partially inside the monitor union the buffer's pixel (0,0) is
    /// NOT `rect.left`/`rect.top`, and FIND IMAGE / IF IMAGE cursor
    /// math must use the true origin (internal notes BH1(a) residual).
    fn capture_screen_rgb24(&self, rect: Rect) -> Option<ScreenCaptureRgb24> {
        // Strict variant (Linux semantics): a rect that had to be
        // clamped to the monitor union would shift/shrink the
        // buffer, which this method's exact-rect contract forbids —
        // return `None` and let origin-aware callers use the
        // located variant. Returning the clamped image here handed
        // strict callers a smaller buffer than the rect they asked
        // for, with no origin to map it back.
        let cap = self.capture_screen_rgb24_located(rect)?;
        (cap.origin_x == rect.left
            && cap.origin_y == rect.top
            && cap.image.width == rect.width()
            && cap.image.height == rect.height())
        .then_some(cap.image)
    }

    fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
        // Geometric check: wrapping `width()` is positive for an
        // overflow-inverted region (`left + width` past i32::MAX).
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        // Intersect with the union of all monitor bounds. A single
        // flaky monitor must not fail the whole capture — skip it.
        let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
        // `Monitor::all()` failure falls back to the main display like
        // `screen_width`/`screen_height` do — a transient enumeration
        // error must not kill every capture.
        let monitors = Monitor::all().unwrap_or_default();
        for m in monitors {
            let (Ok(mx), Ok(my), Ok(mw), Ok(mh)) = (m.x(), m.y(), m.width(), m.height()) else {
                continue;
            };
            let (mx, my) = (mx as i64, my as i64);
            let (mw, mh) = (mw as i64, mh as i64);
            x0 = x0.min(mx);
            y0 = y0.min(my);
            x1 = x1.max(mx + mw);
            y1 = y1.max(my + mh);
        }
        if x1 <= x0 || y1 <= y0 {
            // Enumeration produced nothing usable — clamp to the main
            // display bounds instead of failing outright.
            let b = CGDisplay::main().bounds();
            x0 = b.origin.x as i64;
            y0 = b.origin.y as i64;
            x1 = x0 + b.size.width as i64;
            y1 = y0 + b.size.height as i64;
        }
        let left = (rect.left as i64).clamp(x0, x1);
        let top = (rect.top as i64).clamp(y0, y1);
        let right = (rect.right as i64).clamp(x0, x1);
        let bottom = (rect.bottom as i64).clamp(y0, y1);
        if right <= left || bottom <= top {
            return None;
        }
        let img = CGDisplay::screenshot(
            CGRect::new(
                &CGPoint::new(left as f64, top as f64),
                &CGSize::new((right - left) as f64, (bottom - top) as f64),
            ),
            kCGWindowListOptionOnScreenOnly,
            kCGNullWindowID,
            kCGWindowImageNominalResolution,
        )?;
        // C# draws the CGImage into a `kCGBitmapByteOrder32Big |
        // kCGImageAlphaPremultipliedLast` context and reads RGBA quads.
        // The context is sized in POINTS (the clamped rect), not
        // `img.width()`/`img.height()`: `draw_image` scales the source
        // into the destination rect, collapsing any remaining backing
        // scale factor so consumers get 1 pixel per point.
        let (w, h) = ((right - left) as usize, (bottom - top) as usize);
        if img.width() == 0 || img.height() == 0 {
            return None;
        }
        let space = CGColorSpace::create_device_rgb();
        let mut ctx = CGContext::create_bitmap_context(
            None,
            w,
            h,
            8,
            w * 4,
            &space,
            kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
        );
        ctx.draw_image(
            CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(w as f64, h as f64)),
            &img,
        );
        ctx.flush();
        let rgba = ctx.data();
        if rgba.len() < w * h * 4 {
            return None;
        }
        let mut rgb24 = Vec::with_capacity(w * h * 3);
        for px in rgba.as_chunks::<4>().0 {
            rgb24.extend_from_slice(&[px[0], px[1], px[2]]);
        }
        Some(ScreenCapture {
            origin_x: left as i32,
            origin_y: top as i32,
            image: ScreenCaptureRgb24 {
                width: w as i32,
                height: h as i32,
                rgb24,
            },
        })
    }

    /// 1x1 region capture -> 0xRRGGBB (`GetPixelRgb`). The located
    /// capture's origin must be the requested point: the capture
    /// clamps to the monitor union, so a point just outside it
    /// would otherwise read the nearest edge pixel's colour
    /// instead of reporting unreadable (the Linux arm's check).
    fn get_pixel_rgb(&self, x: i32, y: i32) -> Option<u32> {
        // `x + 1`/`y + 1` overflow-panics in debug builds on i32::MAX
        // coords from crafted .mcr files — wrap like the specified unchecked math.
        let cap = self.capture_screen_rgb24_located(Rect::new(
            x,
            y,
            x.wrapping_add(1),
            y.wrapping_add(1),
        ))?;
        pixel_rgb_from_located_capture(&cap, x, y)
    }

    // ---- windows (`CGWindowListCopyWindowInfo` via `window_list`) ----

    fn foreground_window_title(&self) -> Option<String> {
        // `GetFrontWindow()?.Name` — layer-0 named, z-order first.
        // IF WINDOW IN FOCUS is the playback caller: a failed
        // enumeration must warn unavailable, not silently report
        // "not in focus" forever; a successful enumeration with
        // simply no front window stays silent.
        match window_list::front_window_checked() {
            Some(front) => {
                self.rearm_window_enumeration_warnings();
                self.warn_if_window_names_withheld(&|| false);
                front.map(|w| w.name)
            }
            None => {
                self.warn_window_enumeration_unavailable(
                    crate::backends::macos_pure::WindowEnumerationUse::Lookup,
                    &|| false,
                );
                None
            }
        }
    }

    /// `IsForegroundWindowSpecial`: no front window, or the front
    /// window belongs to this process. The Windows reference compares the
    /// foreground HWND against the record strip's own `this.Handle`
    ///; macOS has no per-window HWND, so the
    /// analogue is `kCGWindowOwnerPID == our pid` — process identity,
    /// NOT the `kCGWindowOwnerName`≈exe-stem string match this used to
    /// do (a renamed binary or localized app name broke it, and any
    /// same-named foreign process could spoof it — w2 6.3 / bead
    /// `open-recorder-rs-qa3`). Residual: like the old check this still
    /// treats ANY own-process window as special where the specified counts
    /// only the strip HWND — narrowing to the strip's
    /// `kCGWindowNumber` needs UI↔engine plumbing that doesn't exist.
    fn is_foreground_window_special(&self) -> bool {
        match window_list::front_window() {
            None => true,
            Some(w) => w.owner_pid == std::process::id() as i32,
        }
    }

    fn get_foreground_window_rect(&self) -> Option<Rect> {
        window_list::front_window().map(|w| w.bounds_rect())
    }

    fn foreground_window_rect_strict(&self) -> Option<Option<Rect>> {
        // `GetFrontWindowBounds` can't fail once a front window exists —
        // a missing bounds dict yields the all-zero rect like the specified
        // `WindowInfo` defaults.
        window_list::front_window().map(|w| Some(w.bounds_rect()))
    }

    /// `GetWindowTitles` — layer-0 titled windows, distinct, z-order.
    fn window_titles(&self) -> Vec<String> {
        // A failed enumeration would silently leave the
        // window-picker combos empty; warn once instead.
        match window_list::window_titles_checked() {
            Some(titles) => {
                self.rearm_window_enumeration_warnings();
                self.warn_if_window_names_withheld(&|| false);
                titles
            }
            None => {
                self.warn_window_enumeration_unavailable(
                    crate::backends::macos_pure::WindowEnumerationUse::List,
                    &|| false,
                );
                Vec::new()
            }
        }
    }

    fn window_exists(&self, title: &str, treat_as_regex: bool) -> bool {
        // `WinApi.WindowExists` semantics, like the Windows/Linux
        // backends: match the layer-0 title list (minimized windows
        // included via `all_windows`) with Trim-equality + Like, or
        // the IgnoreCase regex with invalid-pattern = false. This
        // used to reuse `find_window` — the `GetHWndByCaption`
        // equals-or-Like matcher over windows of ANY layer — so a
        // caption with surrounding spaces (`" Notepad "`) never
        // matched here while matching on Windows/Linux, and
        // non-layer-0 windows (palettes, menus) counted as existing.
        let Some(titles) = window_list::window_titles_checked() else {
            self.warn_window_enumeration_unavailable(
                crate::backends::macos_pure::WindowEnumerationUse::Lookup,
                &|| false,
            );
            return false;
        };
        self.rearm_window_enumeration_warnings();
        self.warn_if_window_names_withheld(&|| false);
        // Edit-dialog Test surface: step-limit abort keeps the
        // deduplicated stderr line, no dialog stacked on the
        // edit dialog.
        window_exists_in_titles_warned(
            titles.iter().map(String::as_str),
            title,
            treat_as_regex,
            None,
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
        let Some(titles) = window_list::window_titles_checked() else {
            // Unavailable, not "not found": warn once (WAIT polls
            // this, dedup keeps it to one), stop-gated.
            self.warn_window_enumeration_unavailable(
                crate::backends::macos_pure::WindowEnumerationUse::Lookup,
                is_stopped,
            );
            return false;
        };
        self.rearm_window_enumeration_warnings();
        self.warn_if_window_names_withheld(is_stopped);
        window_exists_in_titles_warned(
            titles.iter().map(String::as_str),
            title,
            treat_as_regex,
            // Step-limit warning suppressed when a stop lands
            // during enumeration/matching.
            Some(&|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            }),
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
        self.warn_invalid_window_pattern(title, treat_as_regex, is_stopped);
        // Port of MacOSBackend.CloseWindow: activate owner, Cmd+W.
        // Each leg re-checks the stop flag (the script waits can
        // block for seconds): a stop during enumeration or an
        // earlier leg must not still close the window.
        let Some(found) = find_window(
            title,
            treat_as_regex,
            Some(&|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            }),
        ) else {
            self.warn_window_enumeration_unavailable(
                crate::backends::macos_pure::WindowEnumerationUse::Ops,
                is_stopped,
            );
            return;
        };
        self.rearm_window_enumeration_warnings();
        // A merely not-found title stays a silent no-op, unless
        // window names are withheld (then it warns once).
        self.warn_if_window_names_withheld(is_stopped);
        let Some(w) = found else { return };
        if is_stopped() {
            return;
        }
        if w.owner.is_empty() {
            self.warn_window_owner_missing("close window", title, is_stopped);
            return;
        }
        // `PostMessage(WM_CLOSE)` reaches iconic windows on Windows; a
        // Dock-minimized window is not key, so the app's Cmd+W would
        // miss it — restore it first (W4-M3).
        self.deminiaturize_window(&w, title, is_stopped);
        self.activate_app(&w.owner, title, is_stopped);
        // Activating the app alone surfaces its key window, which is
        // not necessarily the matched one: with several windows open,
        // Cmd+W would close whichever document was key instead of
        // the titled target. Raise the matched window first so it
        // becomes key. Best-effort like the other scripts — if the
        // raise fails (AX title differs from the window-list name),
        // Cmd+W still runs, preserving the previous behaviour for
        // the already-key case.
        self.raise_window(&w, title, is_stopped);
        self.apple_script_stoppable(
            &format!(
            "tell application \"System Events\" to tell (first process whose name is {}) to keystroke \"w\" using command down",
                quote(&w.owner)
            ),
            "close window",
            Some(title),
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
        self.warn_invalid_window_pattern(title, treat_as_regex, is_stopped);
        // Port of MacOSBackend.SwitchToWindow. Legs re-check the
        // stop flag like CLOSE: no switch after the abort.
        let Some(found) = find_window(
            title,
            treat_as_regex,
            Some(&|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            }),
        ) else {
            self.warn_window_enumeration_unavailable(
                crate::backends::macos_pure::WindowEnumerationUse::Ops,
                is_stopped,
            );
            return;
        };
        self.rearm_window_enumeration_warnings();
        // A merely not-found title stays a silent no-op, unless
        // window names are withheld (then it warns once).
        self.warn_if_window_names_withheld(is_stopped);
        let Some(w) = found else { return };
        if is_stopped() {
            return;
        }
        if w.owner.is_empty() {
            self.warn_window_owner_missing("switch to window", title, is_stopped);
            return;
        }
        // Win32 `SwitchToWindow` runs `SW_RESTORE` when the
        // target `IsIconic` — a Dock-minimized window must be
        // deminiaturized before app activation can surface it
        // (W4-M3). Maximize is left alone, like the specified behaviour.
        self.deminiaturize_window(&w, title, is_stopped);
        self.activate_app(&w.owner, title, is_stopped);
        // App activation alone surfaces the app's key window,
        // not necessarily the matched one — raise the titled
        // window so SWITCH lands on it when the app has
        // several windows open.
        self.raise_window(&w, title, is_stopped);
    }

    /// Port of MacOSBackend.SetWindowRect — activates the owning app
    /// even when `rect` is `None` (the specified checks `rect.HasValue` only
    /// after `ActivateApp`). `state` carries the swapped `State`
    /// codes the engine passes: 2=maximized, 1=minimized, anything else
    /// = normal — applied via `AXMinimized`/`AXFullScreen` like Win32
    /// `ShowWindow(SW_SHOWMAXIMIZED/SW_SHOWMINIMIZED/SW_SHOWNORMAL)`
    /// (W4-M2; the reference implementation ignored it). The rect leg runs after
    /// the state transition whenever `rect` is `Some`, matching the
    /// Windows backend's ShowWindow-then-SetWindowPos order (the engine
    /// only passes `Some` for state 0, but the backend honours the
    /// contract for any caller).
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
        self.warn_invalid_window_pattern(title, treat_as_regex, is_stopped);
        let Some(found) = find_window(
            title,
            treat_as_regex,
            Some(&|key, msg| {
                if !is_stopped() {
                    self.queue_backend_warning(key, msg);
                }
            }),
        ) else {
            self.warn_window_enumeration_unavailable(
                crate::backends::macos_pure::WindowEnumerationUse::Ops,
                is_stopped,
            );
            return;
        };
        self.rearm_window_enumeration_warnings();
        // A merely not-found title stays a silent no-op, unless
        // window names are withheld (then it warns once).
        self.warn_if_window_names_withheld(is_stopped);
        let Some(w) = found else { return };
        if is_stopped() || w.name.is_empty() {
            return;
        }
        if w.owner.is_empty() {
            self.warn_window_owner_missing("move window", title, is_stopped);
            return;
        }
        // Legs re-check the stop flag like CLOSE: no state/rect
        // change after the abort.
        self.activate_app(&w.owner, title, is_stopped);
        self.window_leg_stoppable(
            &crate::backends::macos_pure::window_state_script(&w.owner, &w.name, state),
            "move window",
            title,
            is_stopped,
        );
        let Some(r) = rect else { return };
        // Probed per half like the state write: an unsupported
        // position/size stays silent and does not block the other
        // half, a refused half warns naming the caption.
        self.window_leg_stoppable(
            &crate::backends::macos_pure::window_rect_script(
                &w.owner,
                &w.name,
                r.left,
                r.top,
                r.width(),
                r.height(),
            ),
            "move window",
            title,
            is_stopped,
        );
    }

    /// `WinApi.GetHWndByCaption` + `GetWindowState` + `GetWndPosition`
    /// (`EditMoveWndForm.btnGetWndPos`).
    fn window_info_by_title(&self, caption: &str) -> Option<(i32, Rect)> {
        match window_info_by_title(caption) {
            Some((info, state_warning, state_answered)) => {
                // A clean enumeration re-arms the unavailable
                // warning, found or not; withheld names warn
                // once like the window-operation legs, since the
                // probe cannot match other applications' windows
                // by title then either.
                self.rearm_window_enumeration_warnings();
                self.warn_if_window_names_withheld(&|| false);
                // A refused state read must not read as a normal
                // window: warn once naming the caption, sharing
                // the window-operations dedup key; a read that
                // answered re-arms it.
                if state_answered {
                    self.forget_backend_warning_key("macos-window-ops");
                }
                if let Some(msg) = state_warning {
                    self.queue_window_ops_warning(msg);
                }
                info
            }
            None => {
                // Enumeration failed: the caption was never
                // searched, so the form zeroing its fields must
                // not look like a not-found caption — warn once
                // naming it.
                let (key, msg) =
                    crate::backends::macos_pure::window_info_enumeration_failure_warning(caption);
                self.queue_backend_warning(key, msg);
                None
            }
        }
    }

    // ---- processes ----

    /// `IfProcessExistsCommand.FindProcessByName` — libproc enumeration +
    /// the shared three-stage matcher (the cross-platform design C# registers
    /// `Host.ProcessExists` for all OSes in `PlatformHost.Register`, so
    /// macOS gets the same coverage; the engine-level command is
    /// cross-platform so this implementation implements it for real).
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
        // warn-once GUI warning for an unevaluatable pattern (or
        // a match collected before a partway enumeration
        // failure) instead of the stderr-only log. The warning
        // is suppressed when a stop lands during
        // enumeration/matching, like the window query above,
        // and the enumeration/record walk itself abandons on
        // stop instead of walking the whole process list.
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
    /// A clean enumeration still re-arms the partway warning on
    /// both surfaces, so a Test after recovery does not leave
    /// playback's warning latched (or vice versa).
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
        // A stop landing during the enumeration or the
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
        // combo. A clean enumeration re-arms the warning.
        let (names, failure) = process::process_names_checked();
        match failure {
            None => self.rearm_process_enumeration_warnings(),
            Some(detail) => {
                let (key, msg) = process::process_names_failure_warning(&detail);
                self.queue_backend_warning(key, msg);
            }
        }
        names
    }

    // ---- misc ----

    /// `IsWaitCursor = () => false` — macOS has no public API for
    /// another app's busy cursor, so WAIT FOR CURSOR cannot work
    /// here; `wait_cursor_supported` stays at its `false` default
    /// and the command warns once instead of silently no-oping.
    fn is_wait_cursor(&self) -> bool {
        false
    }

    fn open_url(&self, url: &str) {
        // The unchecked form keeps the failure in the log (the
        // checked form below is what playback/UI report from).
        if let Err(e) = self.open_url_checked(url) {
            crate::err_line!(
                "openrecorder: warning: {}",
                bounded_warning_line(&format!("could not open {url}: {e}"))
            );
        }
    }

    /// OPEN WEBSITE error surface, like the Windows/Linux arms:
    /// `open` exiting nonzero (no handler, malformed URL) is a
    /// playback error, not silent success. The trait default
    /// assumed success, so this arm never reported a failure.
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        self.open_url_checked_stoppable(url, &|| false)
    }

    fn open_url_checked_stoppable(
        &self,
        url: &str,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if is_stopped() {
            return Ok(());
        }
        // An empty target or a control character in a URL-shaped
        // one must not reach the launcher (see
        // `macro_path::open_url_launch_error`), like the Linux arm.
        if let Some(e) = crate::macro_path::open_url_launch_error(url) {
            return Err(e.to_string());
        }
        // A dash-leading target would be parsed by `open` as an
        // option (its `--` support is unverified on a real Mac —
        // DOC-20): a real dash-leading file opens via its absolute
        // path, anything else is rejected with a clear error
        // instead of reaching the launcher (see
        // `launcher_url_target`, shared with the Linux arm).
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // A schemeless local target first gets its environment
        // spellings expanded (`~/page.html`,
        // `%USERPROFILE%\page.html`), which `open` would otherwise
        // look up literally (see `macro_path`).
        let expanded = crate::macro_path::expand_open_url(url);
        // A spelling expanding to nothing (`$EMPTY`) is the same
        // empty target refused above, one step later.
        if crate::macro_path::expanded_launch_target_is_empty(&expanded) {
            return Err("the address is empty".to_string());
        }
        let target = crate::backends::launcher_url_target(&expanded, &cwd)?;
        let mut cmd = Command::new("/usr/bin/open");
        // Pin the launcher's working directory explicitly: a
        // relative local target resolves against it, and the
        // recorder's cwd at launch is the directory every other
        // relative path in the macro uses.
        cmd.current_dir(&cwd);
        cmd.arg(&target);
        match output_with_timeout_stoppable(cmd, Duration::from_secs(5), is_stopped) {
            Some(out) if out.status.success() => Ok(()),
            Some(out) => Err(format!("open exited with {}", out.status)),
            // Stop abandoned the launcher wait: the launch already
            // happened, playback just must finish promptly.
            None if is_stopped() => Ok(()),
            None => Err("open did not finish".to_string()),
        }
    }

    /// `OpenFile`: `open <file> <args>`; `run_as_admin` elevates
    /// through the administrator password prompt (see
    /// `open_file_checked`). The C# concatenated args into a shell
    /// string; it is split with Windows command-line quoting rules.
    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        // Playback swallows launch failure (specified
        // `try { } catch { }`), but the failure must not pass
        // silently while the macro carries on against a window
        // that never opened — a declined administrator prompt must
        // not pass as a successful elevated launch. Log every
        // failure and queue it for the GUI once per subject,
        // like the Windows arm: stderr alone is invisible in
        // the GUI app, and a second file failing must not be
        // suppressed by the first.
        match self.open_file_checked(path, arguments, run_as_admin) {
            Ok(()) => self.forget_backend_warning_key("open-file-failed"),
            Err(e) => self
                .log_and_queue_warning("open-file-failed", format!("could not open {path}: {e}")),
        }
    }

    /// UI Test launch / edit-in-editor error surface, like
    /// `open_url_checked`: `open` exiting nonzero (missing file, no
    /// associated app) is a launch failure, not silent success.
    /// `run_as_admin` runs the target through AppleScript
    /// `do shell script … with administrator privileges` — the
    /// macOS analogue of the Windows `runas` verb / Linux
    /// `pkexec`; it used to be ignored, silently launching
    /// unprivileged. A declined password prompt is an `Err` here.
    fn open_file_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        match self.open_file_checked_stoppable(path, arguments, run_as_admin, is_stopped) {
            Ok(()) => self.forget_backend_warning_key("open-file-failed"),
            // Stop landing during the launcher/prompt wait, with
            // the launch then failing, stays silent instead of
            // queueing the failure warning for the abort.
            Err(e) if !is_stopped() => self
                .log_and_queue_warning("open-file-failed", format!("could not open {path}: {e}")),
            Err(_) => {}
        }
    }

    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        self.open_file_checked_stoppable(path, arguments, run_as_admin, &|| false)
    }

    fn open_file_checked_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if is_stopped() {
            return Ok(());
        }
        // A NUL in the path or arguments can never launch as
        // written, and a control character in a URL-shaped path
        // would be stripped by the browser and open a different
        // address (see `macro_path::open_file_launch_error`):
        // report it like any other launch failure instead of
        // handing the spawn APIs a value they reject with a bare
        // OS error.
        if let Some(e) = crate::macro_path::open_file_launch_error(path, arguments) {
            return Err(e.to_string());
        }
        // Environment spellings (`~/tool.sh`, `$HOME/tool.sh`,
        // `%USERPROFILE%\notes.txt`) expand first: `ShellExecuteW`
        // expands `%VAR%` on Windows, but `open` expands nothing,
        // so the literal spelling silently missed (see
        // `macro_path`). Arguments expand the same way, before the
        // quote-aware split downstream.
        let expanded_path = crate::macro_path::expand_open_file_path(path);
        let expanded_args = crate::macro_path::expand_open_file_arguments(arguments);
        let arguments: &str = &expanded_args;
        // Windows-authored `sub\file` spelling resolves to the real
        // file first (see `macro_path`); `open` would otherwise look
        // for a literal backslash-named file.
        let resolved = crate::macro_path::resolve_existing(&expanded_path);
        // A spelling expanding to nothing (`$EMPTY`) is the same
        // empty target `open_file_launch_error` refuses above, one
        // step later, like the Linux arm.
        if crate::macro_path::expanded_launch_target_is_empty(&resolved) {
            return Err("the path is empty".to_string());
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // A bare name (`python3`, `Safari`) resolves against the
        // cwd, `PATH`, the standard tool locations a GUI launch's
        // minimal `PATH` omits, and the application folders —
        // `open` itself does no `PATH` lookup, so the bare name
        // used to fail unless the file sat in the cwd (see
        // `macos_resolve_bare_name`). Unresolved targets fall
        // through verbatim, except a dash-leading relative path
        // (`-notes.txt`, even `--args` itself), which absolutises
        // against the cwd so `open` never parses it as an option
        // (see `launcher_file_target`).
        let target = crate::backends::macos_resolve_bare_name(
            &resolved,
            &cwd,
            std::env::var_os("PATH").as_deref(),
            &macos_standard_bin_dirs(),
            &macos_app_dirs(),
            &|p| p.exists(),
            &|p| {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(p)
                    .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
            },
            // Entry names for the case-insensitive bundle scan a
            // case-sensitive volume needs (`safari` ->
            // `Safari.app`); an unreadable folder scans empty.
            // At most one entry past the resolver's remaining
            // scan budget is collected (error entries count, so
            // the listing itself stays bounded), and the
            // resolver skips an over-budget folder whole.
            &|dir, limit| {
                std::fs::read_dir(dir)
                    .map(|entries| {
                        entries
                            .take(limit + 1)
                            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
                            .collect()
                    })
                    .unwrap_or_default()
            },
        )
        .unwrap_or_else(|| crate::backends::launcher_file_target(&resolved, &cwd));
        // The arguments split once, here: the direct arm passes
        // them verbatim (its cwd is pinned, so relative paths
        // resolve as authored), the document/app arms pin the
        // relative tokens that name an existing entry under the
        // cwd (LaunchServices gives the opened app its own
        // working directory, so they would otherwise resolve
        // against `/` — see `pin_open_file_argument_paths`).
        let split_args = crate::backends::split_arguments(arguments);
        let pinned_args =
            crate::backends::pin_open_file_argument_paths(&split_args, &cwd, &|p| p.exists());
        // A regular executable file runs directly so its working
        // directory can be pinned to the recorder's cwd, like the
        // Windows/Linux arms and the admin arm below; a document,
        // folder or `.app` bundle goes through `/usr/bin/open` so
        // LaunchServices picks the associated app (see
        // `macos_open_file_is_direct_executable`). The probe
        // resolves a relative target against the process cwd,
        // which is the `cwd` read above.
        let is_executable_file = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&target)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        };
        if run_as_admin {
            // `do shell script` does not inherit this process's
            // working directory, so a relative target that exists
            // here would resolve against the shell's cwd instead.
            // Absolutise it; a missing/scheme target passes through
            // and fails (or dispatches) as before.
            let target = {
                let p = std::path::Path::new(&target);
                if p.is_relative() && cwd.join(p).exists() {
                    cwd.join(p).to_string_lossy().into_owned()
                } else {
                    target
                }
            };
            // A regular executable runs directly (backgrounded by
            // the shell command, cwd entered first, arguments
            // verbatim); a document, folder or `.app` bundle goes
            // through `/usr/bin/open` so LaunchServices picks the
            // associated app, elevated — with its relative
            // argument paths pinned, since the shell's `cd` does
            // not reach the app's working directory.
            let shell_command = crate::backends::macos_admin_shell_command(
                &target,
                if is_executable_file {
                    &split_args
                } else {
                    &pinned_args
                },
                is_executable_file,
                cwd.to_str(),
            );
            // The shell command travels as an `osascript` argv
            // item, never interpolated into the AppleScript source,
            // so no AppleScript-level quoting can break out of it.
            let mut cmd = Command::new("/usr/bin/osascript");
            cmd.args([
                "-e",
                "on run argv",
                "-e",
                "do shell script (item 1 of argv) with administrator privileges",
                "-e",
                "end run",
                "--",
                &shell_command,
            ]);
            // The password prompt waits for the user, like the
            // Windows UAC prompt blocks `ShellExecuteW`: the 5 s
            // launcher bound would kill it mid-typing. Ten minutes
            // still bounds a prompt nobody answers. The wait is
            // stoppable like the plain `open` arm below, though: a
            // playback stop during the prompt abandons the wait
            // (the prompt itself is left to the user, as at the
            // deadline) instead of holding playback finish for up
            // to ten minutes.
            return match output_with_timeout_stoppable(cmd, Duration::from_secs(600), is_stopped) {
                Some(out) if out.status.success() => Ok(()),
                Some(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let detail = stderr.lines().map(str::trim).find(|l| !l.is_empty());
                    match detail {
                        Some(detail) => Err(format!("elevated launch failed: {detail}")),
                        None => Err(format!("elevated launch failed ({})", out.status)),
                    }
                }
                None if is_stopped() => Ok(()),
                None => Err("elevated launch did not finish".to_string()),
            };
        }
        if crate::backends::macos_open_file_is_direct_executable(&target, is_executable_file) {
            // Plain program: spawn it detached with the cwd
            // pinned instead of handing it to LaunchServices,
            // whose working directory is not the macro's folder.
            // A spawn failure (missing interpreter, wrong
            // architecture) surfaces as the launch error, like
            // the Linux direct arm, instead of `open`'s
            // associated-app detour. A stop landing during
            // resolution launches nothing.
            if is_stopped() {
                return Ok(());
            }
            return crate::backends::spawn_open_file_program_detached(&target, &split_args, &cwd)
                .map_err(|e| format!("could not run {target}: {e}"));
        }
        let mut cmd = Command::new("/usr/bin/open");
        // Pin the launcher's working directory explicitly, like
        // `open_url_checked_stoppable`: a relative target
        // resolves against the recorder's cwd at launch.
        cmd.current_dir(&cwd);
        // Arguments go after `--args` so they reach the opened
        // application's argv; appended bare, `open` would treat
        // each as another file to open (see `macos_open_file_argv`).
        cmd.args(crate::backends::macos_open_file_argv(&target, &pinned_args));
        // cross-platform design `Run` does `WaitForExit(5000)` — a bare `spawn()` drop
        // leaves `open` unreaped (zombie) and skips the bounded wait.
        match output_with_timeout_stoppable(cmd, Duration::from_secs(5), is_stopped) {
            Some(out) if out.status.success() => Ok(()),
            Some(out) => Err(format!("open exited with {}", out.status)),
            None if is_stopped() => Ok(()),
            None => Err("open did not finish".to_string()),
        }
    }

    /// Port of MacOSBackend.Shutdown: 2 -> restart, 0 -> log out, else shut down.
    fn shutdown_system(&self, code: i32) {
        self.shutdown_system_stoppable(code, &|| false);
    }

    fn shutdown_system_stoppable(&self, code: i32, is_stopped: &dyn Fn() -> bool) {
        let event = match code {
            2 => "restart",
            0 => "log out",
            _ => "shut down",
        };
        // A refused Apple Event (Automation permission denied, an
        // app vetoing logout) used to reach stderr only — invisible
        // in the GUI app — while playback carried on as if the
        // machine were going down. Queue the first failure for the
        // GUI, like the window-operation scripts; playback itself
        // continues.
        // Stoppable wait: a stop at entry fires nothing, and a
        // stop during the script wait abandons it without the
        // failure warning — the request already issued is left
        // to the OS.
        match run_apple_script_stoppable(
            &format!("tell application \"System Events\" to {event}"),
            "shutdown",
            None,
            is_stopped,
        ) {
            None if !is_stopped() => {
                self.forget_backend_warning_key("macos-shutdown-failed");
            }
            None => {}
            Some(msg) => {
                if is_stopped() {
                    return;
                }
                self.queue_backend_warning(
                    "macos-shutdown-failed",
                    format!(
                        "{msg} — the {event} did not happen; shutdown commands need \
                         Automation permission for System Events (System Settings \
                         > Privacy & Security > Automation)"
                    ),
                );
            }
            Some(_) => {}
        }
    }

    /// `LockWorkStation` -> CGSession -suspend.
    fn lock_workstation(&self) {
        self.lock_workstation_stoppable(&|| false);
    }

    fn lock_workstation_stoppable(&self, is_stopped: &dyn Fn() -> bool) {
        // Same stderr-only trap as shutdown above, with a security
        // flavour: the user walks away believing the workstation
        // locked. Queue the first failure for the GUI once.
        match run_tool_stoppable(
            "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession",
            &["-suspend"],
            "lock workstation",
            is_stopped,
        ) {
            None if !is_stopped() => self.forget_backend_warning_key("macos-lock-failed"),
            None => {}
            Some(msg) => {
                if is_stopped() {
                    return;
                }
                self.queue_backend_warning(
                    "macos-lock-failed",
                    format!("{msg} — the workstation is NOT locked; playback continues"),
                );
            }
        }
    }

    /// `ConnectVpn` -> `scutil --nc start <name>`, then poll
    /// `scutil --nc status <name>` until `Connected`. `start` alone
    /// is fire-and-forget: it returns once the request is accepted,
    /// before the tunnel is up — and before an auth/handshake
    /// failure sends it back to `Disconnected` — so reporting
    /// success on its exit code let the following commands race a
    /// tunnel that might never come up. The Linux `nmcli --wait`
    /// and Windows dial-dialog arms both block until activation
    /// settles; this arm now does too, bounded by the same ~65 s
    /// (a credential prompt needs longer than `run_tool_stoppable`'s 5 s).
    /// A failure is a playback error: the following commands must
    /// not run believing the VPN is up.
    fn connect_vpn(&self, name: &str) {
        self.connect_vpn_stoppable(name, &|| false);
    }

    fn connect_vpn_stoppable(&self, name: &str, is_stopped: &dyn Fn() -> bool) {
        // Stoppable waits: a stop at entry dials nothing, and a
        // stop during the up-to-65 s activation abandons the wait
        // silently — no playback error for an abort the user
        // asked for. The activation already issued is left to
        // settle; killing `scutil` would not retract it.
        if is_stopped() {
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(65);
        let mut cmd = Command::new("/usr/sbin/scutil");
        cmd.args(crate::backends::macos_connect_vpn_argv(name))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match output_with_timeout_stoppable(cmd, Duration::from_secs(65), is_stopped) {
            Some(out) if out.status.success() => {}
            // A failure verdict arriving as stop lands stays
            // silent, like the Linux VPN arm.
            Some(out) if !is_stopped() => {
                panic!("scutil exited with {} connecting to {name:?}", out.status)
            }
            Some(_) => return,
            None if is_stopped() => return,
            None => panic!("scutil did not finish connecting to {name:?}"),
        }
        // Poll the status word. `Disconnected` only counts as
        // failure once the service has been seen leaving it
        // (`Connecting`) or a grace period has passed — the first
        // read after `start` can still show the pre-start state.
        let started = std::time::Instant::now();
        let mut seen_connecting = false;
        loop {
            if is_stopped() {
                return;
            }
            let mut cmd = Command::new("/usr/sbin/scutil");
            cmd.args(crate::backends::macos_connect_vpn_status_argv(name))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            match output_with_timeout_stoppable(cmd, Duration::from_secs(5), is_stopped) {
                Some(out) if out.status.success() => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    match crate::backends::macos_scutil_status_word(&stdout) {
                        Some("Connected") => return,
                        Some("Connecting") | Some("Disconnecting") => {
                            seen_connecting = true;
                        }
                        Some("Disconnected")
                            if (seen_connecting || started.elapsed() > Duration::from_secs(5))
                                && !is_stopped() =>
                        {
                            panic!(
                                "VPN {name:?} disconnected before connecting \
                                 (scutil --nc status: Disconnected)"
                            );
                        }
                        _ => {}
                    }
                }
                Some(out) if !is_stopped() => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let detail = stderr.lines().map(str::trim).find(|l| !l.is_empty());
                    match detail {
                        Some(detail) => panic!(
                            "scutil --nc status exited with {} for {name:?}: {detail}",
                            out.status
                        ),
                        None => {
                            panic!("scutil --nc status exited with {} for {name:?}", out.status)
                        }
                    }
                }
                Some(_) => return,
                None if is_stopped() => return,
                None => panic!("scutil --nc status did not finish for {name:?}"),
            }
            if std::time::Instant::now() >= deadline && !is_stopped() {
                panic!("VPN {name:?} did not reach Connected within 65s");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// No macOS equivalent of Win32 BlockInput. `CGEventTap` posting
    /// could theoretically suppress HID events but requires Accessibility
    /// and is fragile; documented as unsupported. The block reports
    /// `false` (playback warns once); the release reports `true` —
    /// this host never blocked anything, so input is confirmed
    /// unblocked and cleanup must not retain/retry a phantom block.
    fn block_input(&self, block: bool) -> bool {
        !block
    }

    /// `Environment.TickCount64`/`timeGetTime` are monotonic — the
    /// host.rs default (unix-epoch millis) can jump backwards on clock
    /// adjustments. WAIT FOR timeouts and recorded DELAY durations are
    /// measured against this clock, so it must share `tick_ms()` with
    /// `last_injected_input_ms` (same time base for the grace check).
    fn tick_count(&self) -> i64 {
        tick_ms()
    }

    fn set_keep_awake(&self, awake: bool) {
        // Mirror the Linux arm: a failed assertion must not pass
        // silently while a long macro runs unprotected against
        // display sleep / the lock screen. One-time warning via
        // the backend-warning queue (GUI + stderr).
        let failure = {
            let mut state = self.keep_awake.lock().unwrap_or_else(|e| e.into_inner());
            if awake && !state.acquire() {
                Some((
                    "keep-awake",
                    "could not prevent display sleep/screensaver \
                     (power assertion failed); a long macro may be \
                     interrupted by sleep or screen lock",
                ))
            } else if !awake && !state.release() {
                Some((
                    "keep-awake-release",
                    "could not release the display-sleep assertion; \
                     the display may stay awake until the app exits",
                ))
            } else {
                None
            }
        };
        match failure {
            Some((key, msg)) => self.queue_backend_warning(key, msg.to_string()),
            None if awake => self.forget_backend_warning_key("keep-awake"),
            None => self.forget_backend_warning_key("keep-awake-release"),
        }
    }

    fn last_injected_input_ms(&self) -> i64 {
        self.last_injected_input_ms.load(Ordering::Relaxed)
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

// ----------------------------------------------------------- windows -----

/// cross-platform design `WindowTitleExists`/`FindWindow` shared matcher: regex is
/// `RegexOptions.IgnoreCase` (invalid pattern -> no match, the specified
/// `catch {}`), otherwise `Equals(OrdinalIgnoreCase) || Like` — no
/// `Trim()` on either side (unlike the Windows `WindowExists` path).
fn window_title_matches(title: &str, candidate: &str, treat_as_regex: bool) -> bool {
    window_title_matches_warned(title, candidate, treat_as_regex, None)
}

/// [`window_title_matches`] with the step-limit warning routed to
/// `warn` (GUI queue on playback — the scan recompiles and
/// re-evaluates per window, so a catastrophic pattern used to log
/// per window per execution).
fn window_title_matches_warned(
    title: &str,
    candidate: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
) -> bool {
    // Blank caption (invalid in every edit dialog, reachable
    // from a hand-edited file): match nothing — the empty
    // pattern `Like`/regex-matches every titled window, so
    // CLOSE/SWITCH/MOVE WINDOW would act on an arbitrary one.
    // An ignorable-only caption names nothing the same way
    // (see `window_caption_is_blank`).
    if crate::command::window_caption_is_blank(title) {
        return false;
    }
    if treat_as_regex {
        // .NET-only syntax (AC20) is valid C# but unevaluatable here:
        // no match (the specified `catch {}` equivalent), never a panic. Named
        // groups translate and match exactly; invalid-in-both patterns
        // also yield no match on this backend, like the specified catch.
        return match crate::dotnet_regex::compile_user_regex(title, true) {
            crate::dotnet_regex::UserRegex::Ready(re) => re.is_match(candidate),
            crate::dotnet_regex::UserRegex::Fancy(re) => {
                crate::dotnet_regex::fancy_is_match_warned(&re, candidate, title, warn)
            }
            crate::dotnet_regex::UserRegex::Balancing(re) => re.is_match_warned(candidate, warn),
            _ => false,
        };
    }
    fold_case_simple(candidate) == fold_case_simple(title) || like(candidate, title)
}

/// Port of `MacOSBackend.FindWindow` — first window (any layer, like
/// the specified `GetOnscreenWindows` scan) whose name equals
/// (case-insensitive), wildcard-`like`s, or regex-matches `title`.
/// Uses [`window_list::all_windows`] so minimized (Dock-icon) windows
/// match too — the Windows `EnumDesktopWindows` + `IsWindowVisible`
/// enumeration sees iconic windows (W4-M3).
fn find_window(
    title: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
) -> Option<Option<window_list::WindowEntry>> {
    // Outer `None`: enumeration failed (unavailable — callers
    // warn); `Some(None)`: enumerated fine, no match (silent
    // not-found, like every backend).
    Some(window_list::all_windows()?.into_iter().find(|w| {
        !w.name.is_empty() && window_title_matches_warned(title, &w.name, treat_as_regex, warn)
    }))
}

/// `WinApi.GetHWndByCaption` (the button's hardcoded non-regex arm:
/// `Equals(OrdinalIgnoreCase) || Like`) + `GetWindowState` +
/// `GetWndPosition`. Only layer-0 named windows are candidates — the
/// top-level desktop windows `EnumDesktopWindows` enumerates, and the
/// same set the title combo lists. Uses [`window_list::all_windows`]
/// so minimized windows can be probed too (W4-M3; `EnumDesktopWindows`
/// sees iconic windows).
fn window_info_by_title(caption: &str) -> Option<(Option<(i32, Rect)>, Option<String>, bool)> {
    // Outer `None`: enumeration failed (unavailable — the caller
    // warns naming the caption); `Some((None, ..))`: enumerated
    // fine, no match (silent not-found, like every backend). The
    // warning/answered pair carries the state query's outcome so
    // a refused read warns instead of posing as a normal window.
    let found = window_list::all_windows()?.into_iter().find(|w| {
        w.layer == 0 && !w.name.is_empty() && window_title_matches(caption, &w.name, false)
    });
    Some(match found {
        None => (None, None, false),
        Some(w) => {
            let query = window_ax_state(&w, caption);
            (
                Some((query.state, w.bounds_rect())),
                query.warning,
                query.answered,
            )
        }
    })
}

/// `WinApi.GetWindowState` on macOS — System Events exposes
/// `AXMinimized`/`AXFullScreen`, mapped onto the stored
/// `MoveWindowCommand.state` codes (1 minimized, 2 maximized).
/// Each attribute is probed and read separately: an unsupported
/// one stays silent without hiding the other, while a refused
/// read (vanished/renamed window, denied permission) warns
/// naming the caption instead of collapsing to Normal (0) like
/// the old single unprobed script.
fn window_ax_state(
    w: &window_list::WindowEntry,
    caption: &str,
) -> crate::backends::macos_pure::WindowStateQuery {
    use crate::backends::macos_pure::WindowStateQuery;
    if w.owner.is_empty() || w.name.is_empty() {
        return WindowStateQuery {
            state: 0,
            warning: Some(crate::backends::macos_pure::window_owner_missing_warning(
                "read window state",
                caption,
            )),
            answered: false,
        };
    }
    let script = crate::backends::macos_pure::window_state_query_script(&w.owner, &w.name);
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.arg("-e").arg(script);
    cmd.stdin(Stdio::null());
    // `wait_with_output` only captures piped stdout — without this the
    // AX query result is always empty and state reports Normal (0).
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    match output_with_timeout(cmd, Duration::from_secs(5)) {
        Some(out) => crate::backends::macos_pure::window_state_query_outcome(
            caption,
            Some((out.status.success(), &out.status.to_string())),
            &out.stdout,
            &out.stderr,
        ),
        None => crate::backends::macos_pure::window_state_query_outcome(caption, None, &[], &[]),
    }
}

// ------------------------------------------------------------ osascript ---

fn quote(s: &str) -> String {
    crate::backends::macos_pure::apple_script_quote(s)
}

/// Run one `osascript -e` script with a bounded spawn+wait and
/// return its failure message, if any. The specified `AppleScript`
/// helper does `p?.WaitForExit(3000)`, so the caller blocks until
/// the script exits or the 3 s deadline kills it. The wait is
/// load-bearing, not just hygiene: `activate_app` must COMPLETE
/// before a dependent keystroke/position script spawns or the
/// action can fire before the app is frontmost (wrong-window
/// close, flaky MOVE WINDOW). A wedged `osascript` stalls the
/// caller at most 3 s — same as the specified behaviour. Stdout
/// is piped (and discarded) so a script result cannot leak onto
/// the app's stdout; stderr is piped for the failure detail.
/// Run one `osascript -e` script polling the playback stop flag: a stop at
/// entry spawns nothing, and a stop mid-wait abandons it. Both
/// read as the `None`-output failure message, so callers passing
/// a real stop flag must re-check it before warning.
fn run_apple_script_stoppable(
    script: &str,
    what: &str,
    caption: Option<&str>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<String> {
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.arg("-e").arg(script);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    match output_with_timeout_stoppable(cmd, Duration::from_secs(3), is_stopped) {
        Some(out) => crate::backends::macos_pure::apple_script_failure_message(
            what,
            caption,
            Some((out.status.success(), &out.status.to_string())),
            &out.stderr,
        ),
        None => crate::backends::macos_pure::apple_script_failure_message(what, caption, None, &[]),
    }
}

/// Run one probed window-operation leg (restore/raise/state
/// write) and classify its outcome marker: unsupported stays
/// silent, a refusal carries the warning wording. Same bounded,
/// stop-polled wait as [`run_apple_script_stoppable`]; a stop
/// mid-wait abandons the run and reads as a refusal, so callers
/// must re-check the stop flag before warning.
fn run_window_leg_stoppable(
    script: &str,
    what: &str,
    caption: &str,
    is_stopped: &dyn Fn() -> bool,
) -> crate::backends::macos_pure::WindowLegOutcome {
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.arg("-e").arg(script);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    match output_with_timeout_stoppable(cmd, Duration::from_secs(3), is_stopped) {
        Some(out) => crate::backends::macos_pure::window_leg_outcome(
            what,
            caption,
            Some((out.status.success(), &out.status.to_string())),
            &out.stdout,
            &out.stderr,
        ),
        None => crate::backends::macos_pure::window_leg_outcome(what, caption, None, &[], &[]),
    }
}

impl MacosHost {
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

    /// Queue the warn-once GUI warning for a window-op title
    /// pattern that is invalid as a regular expression in every
    /// engine. `find_window` matches nothing for it, so the
    /// command no-ops; without this the typo'd pattern was
    /// indistinguishable from "window not open" on this backend.
    /// The unevaluatable-syntax case is already warned by the
    /// command layer and is not repeated here.
    fn warn_invalid_window_pattern(
        &self,
        title: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if let Some((key, msg)) =
            crate::backends::macos_pure::invalid_window_pattern_warning(title, treat_as_regex)
        {
            // Re-check after the pattern compile: no warning for
            // a command the user just aborted.
            if !is_stopped() {
                self.queue_backend_warning(&key, msg);
            }
        }
    }

    /// Window-operation script (close/switch/move and their
    /// activate/raise/restore legs). Failures used to be discarded
    /// entirely, so a denied Automation permission or a vanished
    /// process made CLOSE/SWITCH/MOVE WINDOW silently do nothing
    /// while playback carried on. Queue a one-time backend
    /// warning (GUI + stderr) instead; every leg shares one dedup
    /// key so a single permission denial warns once, not once per
    /// leg. The probed legs (restore/raise/state) go through
    /// [`Self::window_leg_stoppable`] instead, which keeps a
    /// merely unsupported attribute/action silent.
    /// The above with the stop flag: a
    /// stop at entry spawns nothing, a stop mid-wait abandons the
    /// script wait, and a failure racing the stop queues no
    /// warning (the dedup slot survives for the next unstopped
    /// failure). A script that still completed re-arms the
    /// warning even if the stop landed during it — the success
    /// is real either way.
    fn apple_script_stoppable(
        &self,
        script: &str,
        what: &str,
        caption: Option<&str>,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if is_stopped() {
            return;
        }
        match run_apple_script_stoppable(script, what, caption, is_stopped) {
            None => self.forget_backend_warning_key("macos-window-ops"),
            Some(msg) if !is_stopped() => self.queue_window_ops_warning(msg),
            Some(_) => {}
        }
    }

    fn queue_window_ops_warning(&self, msg: String) {
        self.queue_backend_warning(
            "macos-window-ops",
            format!(
                "{msg} — window commands need Automation \
                 permission for System Events (System Settings \
                 > Privacy & Security > Automation)"
            ),
        );
    }

    /// Probed window-operation leg (restore/raise/MOVE WINDOW
    /// state write): an unsupported attribute/action stays silent
    /// and does not re-arm the warning, an applied leg re-arms it,
    /// and a refused leg queues the warn-once warning naming the
    /// caption. Stop-gated like [`Self::apple_script_stoppable`]:
    /// a stop at entry spawns nothing and a failure racing the
    /// stop queues no warning.
    fn window_leg_stoppable(
        &self,
        script: &str,
        what: &str,
        caption: &str,
        is_stopped: &dyn Fn() -> bool,
    ) {
        use crate::backends::macos_pure::WindowLegOutcome;
        if is_stopped() {
            return;
        }
        match run_window_leg_stoppable(script, what, caption, is_stopped) {
            WindowLegOutcome::Applied => self.forget_backend_warning_key("macos-window-ops"),
            WindowLegOutcome::Unsupported => {}
            WindowLegOutcome::Refused(msg) if !is_stopped() => self.queue_window_ops_warning(msg),
            WindowLegOutcome::Refused(_) => {}
        }
    }

    /// Warn once when window names are withheld by a denied
    /// Screen Recording permission, so a title lookup that can
    /// never match does not read as a plain not-found. The
    /// preflight is checked first: with permission granted (the
    /// normal case) this costs no extra enumeration. A granted
    /// permission or a named other-owned window re-arms the
    /// warning. Stop-gated like the refusal warning.
    fn warn_if_window_names_withheld(&self, is_stopped: &dyn Fn() -> bool) {
        let (key, msg) = crate::backends::macos_pure::window_names_withheld_warning();
        if permissions::preflight_screen_recording() {
            self.forget_backend_warning_key(key);
            return;
        }
        let Some(windows) = window_list::all_windows() else {
            return;
        };
        let own_pid = std::process::id() as i32;
        let mut other_layer0 = 0usize;
        let mut other_layer0_named = 0usize;
        for w in &windows {
            if w.layer == 0 && w.owner_pid != own_pid {
                other_layer0 += 1;
                if !w.name.is_empty() {
                    other_layer0_named += 1;
                }
            }
        }
        if crate::backends::macos_pure::window_names_withheld(
            false,
            other_layer0,
            other_layer0_named,
        ) {
            if !is_stopped() {
                self.queue_backend_warning(key, msg.to_string());
            }
        } else {
            self.forget_backend_warning_key(key);
        }
    }

    /// Queue the warn-once unavailable warning for a failed
    /// window enumeration, stop-gated like the refusal warning.
    fn warn_window_enumeration_unavailable(
        &self,
        use_: crate::backends::macos_pure::WindowEnumerationUse,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if !is_stopped() {
            let (key, msg) =
                crate::backends::macos_pure::window_enumeration_unavailable_warning(use_);
            self.queue_backend_warning(key, msg.to_string());
        }
    }

    /// A successful window enumeration ends the failure episode
    /// on every surface (lookup, ops, picker list, MOVE-dialog
    /// probe): re-arm the whole family, not just this surface's
    /// key, or a later failure on another surface stays silent
    /// (a clean picker scan after a playback failure, or vice
    /// versa).
    fn rearm_window_enumeration_warnings(&self) {
        for key in crate::backends::macos_pure::WINDOW_ENUMERATION_WARNING_KEYS {
            self.forget_backend_warning_key(key);
        }
    }

    /// [`Self::rearm_window_enumeration_warnings`] for the
    /// process enumeration (picker list + playback partial);
    /// also re-arms the headless/Test stderr dedup.
    fn rearm_process_enumeration_warnings(&self) {
        crate::backends::macos_pure::rearm_partial_enumeration_warning(
            crate::backends::macos_pure::PROCESS_PARTIAL_ENUMERATION_KEY,
            Some(&|_| {
                for key in crate::backends::macos_pure::PROCESS_ENUMERATION_WARNING_KEYS {
                    self.forget_backend_warning_key(key);
                }
            }),
        );
    }

    /// Found window, no owner name to script: warn naming the
    /// caption (stop-gated, sharing the window-ops dedup key)
    /// instead of the silent not-found return this used to take.
    fn warn_window_owner_missing(&self, op: &str, title: &str, is_stopped: &dyn Fn() -> bool) {
        if !is_stopped() {
            self.queue_backend_warning(
                "macos-window-ops",
                crate::backends::macos_pure::window_owner_missing_warning(op, title),
            );
        }
    }

    fn activate_app(&self, owner: &str, caption: &str, is_stopped: &dyn Fn() -> bool) {
        self.apple_script_stoppable(
            &format!(
                "tell application \"System Events\" to set frontmost of (first process whose name is {}) to true",
                quote(owner)
            ),
            "activate window owner",
            Some(caption),
            is_stopped,
        );
    }

    /// Best-effort `AXMinimized = false` for `w`, restoring a
    /// Dock-minimized window before CLOSE WINDOW (a minimized
    /// window is not key, so the app's Cmd+W would miss it) and
    /// SWITCH TO WINDOW (activation alone cannot surface it).
    /// Probed: a window without the attribute stays silent, a
    /// refused restore warns naming the caption.
    fn deminiaturize_window(
        &self,
        w: &window_list::WindowEntry,
        caption: &str,
        is_stopped: &dyn Fn() -> bool,
    ) {
        self.window_leg_stoppable(
            &crate::backends::macos_pure::deminiaturize_window_script(&w.owner, &w.name),
            "restore window",
            caption,
            is_stopped,
        );
    }

    /// Best-effort `AXRaise` of the matched window — makes it the key
    /// window of its app. `activate_app` alone only brings the app
    /// forward with whichever window was already key, so CLOSE
    /// WINDOW's Cmd+W could close a different document than the
    /// titled target and SWITCH TO WINDOW could land on the wrong
    /// window of a multi-window app. Probed: a window without the
    /// action stays silent, while a refused raise (including an
    /// AX title that differs from the window-list name) warns
    /// naming the caption instead of silently landing elsewhere.
    fn raise_window(
        &self,
        w: &window_list::WindowEntry,
        caption: &str,
        is_stopped: &dyn Fn() -> bool,
    ) {
        self.window_leg_stoppable(
            &crate::backends::macos_pure::raise_window_script(&w.owner, &w.name),
            "raise window",
            caption,
            is_stopped,
        );
    }
}

/// The user's home directory for the bare-name search folders,
/// or `None` when `HOME` is unset or empty.
fn macos_home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

/// Standard tool locations searched after `PATH` itself when
/// resolving a bare-name `OPEN FILE` target (see
/// `macos_resolve_bare_name` and `macos_pure::bare_name_bin_dirs`).
fn macos_standard_bin_dirs() -> Vec<std::path::PathBuf> {
    crate::backends::macos_pure::bare_name_bin_dirs(macos_home_dir().as_deref())
}

/// Application folders searched last for a bare-name `OPEN FILE`
/// target (`Safari` -> `Safari.app`; see
/// `macos_pure::bare_name_app_dirs`).
fn macos_app_dirs() -> Vec<std::path::PathBuf> {
    crate::backends::macos_pure::bare_name_app_dirs(macos_home_dir().as_deref())
}

/// `Run` waits `WaitForExit(5000)` — same bounded-wait contract,
/// polling the playback stop flag (see
/// [`run_apple_script_stoppable`]). Returns the failure message
/// (see `macos_pure::tool_failure_message`) instead of only
/// logging it, so the caller can queue it for the GUI: stderr
/// alone is invisible there.
fn run_tool_stoppable(
    exe: &str,
    args: &[&str],
    what: &str,
    is_stopped: &dyn Fn() -> bool,
) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    match output_with_timeout_stoppable(cmd, Duration::from_secs(5), is_stopped) {
        Some(out) => crate::backends::macos_pure::tool_failure_message(
            what,
            Some((out.status.success(), &out.status.to_string())),
        ),
        None => crate::backends::macos_pure::tool_failure_message(what, None),
    }
}

/// `output()` with a hard timeout — used where stdout is actually
/// needed (`window_ax_state`). A process that hasn't exited by the
/// deadline is killed and `None` is returned (the specified callers treat a
/// failed query as "no match"/default anyway).
///
/// Piped stdout/stderr are drained on threads from spawn, like the
/// Linux `run_system_command` arm: collecting via `wait_with_output`
/// after exit waits for pipe EOF, which a grandchild that inherited
/// the pipe (an agent `open`/`scutil`/`osascript` spawned) can delay
/// arbitrarily past both the child's exit and `timeout`, and output
/// over the ~64 KiB pipe buffer deadlocks the child until the
/// deadline kills it. After exit we allow a bounded grace for EOF,
/// then return whatever was drained — the child's own output is
/// already in the buffer by then; only a grandchild's late bytes
/// can be cut off.
fn output_with_timeout(cmd: Command, timeout: Duration) -> Option<std::process::Output> {
    output_with_timeout_stoppable(cmd, timeout, &|| false)
}

/// [`output_with_timeout`] polling the playback stop flag: a stop
/// landing during the wait abandons it at once (detaching a reaper,
/// never killing the launcher — same outcome as the Linux
/// launcher wait) and returns `None`; callers that pass a real
/// stop flag map that to a prompt `Ok`. A stop already set at
/// entry spawns nothing.
fn output_with_timeout_stoppable(
    mut cmd: Command,
    timeout: Duration,
    is_stopped: &dyn Fn() -> bool,
) -> Option<std::process::Output> {
    if is_stopped() {
        return None;
    }
    // The drain below only sees output the child was piped, but
    // several callers (the `open` launcher, the elevated
    // `osascript` launch) never set stdio up: they inherited the
    // recorder's stdin/stdout/stderr, and the elevated launch's
    // stderr detail — the declined-password reason — was read
    // from a pipe that never existed, so it never surfaced. Set
    // the contract up here, where it is documented, instead of
    // relying on every caller.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    // Stored output is capped (callers read a status or a short AX
    // reply); draining continues past the cap so the child never
    // blocks on a full pipe.
    const CAP: usize = 4 * 1024 * 1024;
    fn drain<R: std::io::Read + Send + 'static>(
        pipe: Option<R>,
    ) -> Option<(Arc<Mutex<Vec<u8>>>, Arc<AtomicBool>)> {
        pipe.map(|mut pipe| {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let done = Arc::new(AtomicBool::new(false));
            let (thread_buf, thread_done) = (Arc::clone(&buf), Arc::clone(&done));
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut buf = thread_buf.lock().unwrap();
                            let room = CAP.saturating_sub(buf.len());
                            buf.extend_from_slice(&chunk[..n.min(room)]);
                        }
                    }
                }
                thread_done.store(true, Ordering::Relaxed);
            });
            (buf, done)
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let grace = std::time::Instant::now() + Duration::from_millis(500);
                while std::time::Instant::now() < grace
                    && [&stdout, &stderr]
                        .into_iter()
                        .flatten()
                        .any(|(_, done)| !done.load(Ordering::Relaxed))
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let take = |pipe: Option<(Arc<Mutex<Vec<u8>>>, Arc<AtomicBool>)>| {
                    pipe.map(|(buf, _)| buf.lock().unwrap().clone())
                        .unwrap_or_default()
                };
                return Some(std::process::Output {
                    status,
                    stdout: take(stdout),
                    stderr: take(stderr),
                });
            }
            Ok(None) if !is_stopped() && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) if is_stopped() => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return None;
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
}

// -------------------------------------------------------- permissions ----

/// macOS TCC permission checks. No prompting UI yet — the `request_*`
/// helpers return the preflight result after triggering the system prompt
/// where the API supports it.
pub mod permissions {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::{CFString, CFStringRef};

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
        fn CGPreflightListenEventAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
        fn CGRequestListenEventAccess() -> bool;
        static kAXTrustedCheckOptionPrompt: CFStringRef;
    }

    /// Accessibility trust — required for `CGEventPost` injection and
    /// `CGEventTap` listeners (hotkeys, watch_any_input, recorder).
    pub fn preflight_accessibility() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    /// Post-event permission — whether synthetic `CGEvent`s this
    /// process posts are actually delivered. Without it event
    /// creation still succeeds and the OS silently drops the
    /// posted event, so the injection arms check this to tell a
    /// landed key/click from a swallowed one. Granted through
    /// the same Accessibility pane as [`preflight_accessibility`].
    pub fn preflight_post_event_access() -> bool {
        unsafe { CGPreflightPostEventAccess() }
    }

    /// Prompt for Accessibility if needed; returns current trust status
    /// (the prompt is asynchronous — re-check after the user acts).
    pub fn request_accessibility() -> bool {
        unsafe {
            let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
            let value = CFBoolean::true_value();
            let dict = CFDictionary::from_CFType_pairs(&[(key, value)]);
            AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef())
        }
    }

    /// Screen Recording trust — required for `xcap` capture.
    pub fn preflight_screen_recording() -> bool {
        core_graphics::access::ScreenCaptureAccess.preflight()
    }

    /// Prompt for Screen Recording if needed (opens System Settings).
    pub fn request_screen_recording() -> bool {
        core_graphics::access::ScreenCaptureAccess.request()
    }

    /// Input Monitoring trust — required by `CGEventTap` listeners on
    /// macOS 10.15+ (hotkey/recording/watch taps).
    pub fn preflight_input_monitoring() -> bool {
        unsafe { CGPreflightListenEventAccess() }
    }

    /// Prompt for Input Monitoring if needed.
    pub fn request_input_monitoring() -> bool {
        unsafe { CGRequestListenEventAccess() }
    }
}

#[cfg(test)]
mod tests {
    use super::{output_with_timeout, window_title_matches, MacosHost};
    use crate::backends::split_arguments;
    use crate::host::PlatformHost;
    use crate::primitives::Rect;

    #[test]
    fn split_arguments_matches_windows_command_line_parsing() {
        // Windows command-line rules: quotes group, `\"` is a literal
        // quote, other backslashes are literal (backslash runs
        // before a quote are pinned in `backends::tests`).
        assert_eq!(
            split_arguments(r#"--flag "a b" c\"d plain"#),
            vec!["--flag", "a b", "c\"d", "plain"]
        );
        assert_eq!(split_arguments(""), Vec::<String>::new());
        assert_eq!(split_arguments("  a   b  "), vec!["a", "b"]);
        // A lone trailing backslash stays literal.
        assert_eq!(split_arguments(r"a\"), vec!["a\\"]);
        // Empty arguments are emitted for bare quote pairs.
        assert_eq!(split_arguments(r#"a "" b"#), vec!["a", "", "b"]);
        assert_eq!(split_arguments(r#"""""#), vec![""]);
        // An unbalanced quote opens a group that runs to end-of-string.
        assert_eq!(split_arguments(r#"a "b c"#), vec!["a", "b c"]);
    }

    #[test]
    fn send_key_failure_queues_warn_once() {
        // An unmapped VK posts nothing; that used to be discarded
        // silently while playback continued as if the key landed.
        // Now the first failure queues the warn-once GUI warning
        // and repeats stay deduplicated. 0xFF has no macOS keycode
        // and no media-key mapping, so nothing is injected.
        let host = MacosHost::new();
        host.send_key(0xFF, crate::primitives::KeyboardEventType::KeyDown);
        host.send_key(0xFF, crate::primitives::KeyboardEventType::KeyUp);
        let warnings = host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("VK 0xFF"), "{warnings:?}");
        assert!(warnings[0].contains("no macOS equivalent"), "{warnings:?}");
        assert!(host.take_backend_warnings().is_empty());
        // A different unmapped key gets its own warning instead
        // of being swallowed by the first, whichever entry point
        // sends it: `send_keybd_event` (the clipboard-chord arm)
        // routes through `send_key`, and the checked release of
        // an unmapped key is a vacuous success (nothing to retry).
        host.send_key(0xFE, crate::primitives::KeyboardEventType::KeyDown);
        host.send_keybd_event(0xFD, crate::primitives::KeyboardEventType::KeyDown);
        assert!(host.send_key_checked(0xFF, crate::primitives::KeyboardEventType::KeyUp));
        let warnings = host.take_backend_warnings();
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert!(warnings[0].contains("VK 0xFE"), "{warnings:?}");
        assert!(warnings[1].contains("VK 0xFD"), "{warnings:?}");
    }

    #[test]
    fn invalid_window_pattern_queues_warn_once_per_pattern() {
        // A pattern invalid in every engine matches nothing, so
        // CLOSE/SWITCH/MOVE no-op; that used to be silent here.
        // Now the pattern queues one warn-once GUI warning and
        // repeats — including via a different command — stay
        // deduplicated.
        let host = MacosHost::new();
        host.close_window_by_title("([", true);
        host.close_window_by_title("([", true);
        host.switch_to_window_by_title("([", true);
        host.set_window_rect_by_title("([", true, 0, None);
        // Valid pattern and the non-regex arm stay silent.
        host.close_window_by_title("zzz-no-such-window-.*", true);
        host.close_window_by_title("([", false);
        let warnings = host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|w| w.contains("not a valid regular expression")),
            "{warnings:?}"
        );
    }

    #[test]
    fn window_title_regex_is_case_insensitive() {
        // cross-platform design `RegexOptions.IgnoreCase` — a lowercase pattern must match
        // an uppercase title (the pre-fix port used a case-sensitive regex).
        assert!(window_title_matches("note.*", "My NOTEpad", true));
        assert!(!window_title_matches("note.*", "Other", true));
        // Invalid regex -> no match (`catch {}`).
        assert!(!window_title_matches("([", "anything", true));
    }

    #[test]
    fn window_title_plain_is_ordinal_ignore_case_or_like() {
        // `Equals(OrdinalIgnoreCase)` — no Trim on either side.
        assert!(window_title_matches("Notepad", "notepad", false));
        assert!(!window_title_matches("Notepad ", "Notepad", false));
        // `Like` wildcard fallback, unanchored + case-insensitive.
        assert!(window_title_matches(
            "*notepad",
            "Untitled - NOTEPAD",
            false
        ));
        assert!(!window_title_matches("Other", "Notepad", false));
        // Blank caption (hand-edited file) matches nothing in
        // either mode instead of an arbitrary titled window.
        for blank in ["", "   "] {
            assert!(!window_title_matches(blank, "Untitled - Notepad", false));
            assert!(!window_title_matches(blank, "Untitled - Notepad", true));
        }
    }

    #[test]
    fn raise_window_script_targets_named_window() {
        // CLOSE/SWITCH must raise the matched window itself, not
        // just activate its app (whose key window may be another
        // document). Owner/name are quoted like every other script.
        let script = crate::backends::macos_pure::raise_window_script("TextEdit", "Doc \"B\"");
        assert!(script.contains("(first process whose name is \"TextEdit\")"));
        assert!(script.contains("name of every action of window \"Doc \\\"B\\\"\""));
        assert!(script.contains("perform action \"AXRaise\" of window"));
    }

    #[test]
    fn output_with_timeout_does_not_wait_for_grandchild_stdout() {
        // Regression: collecting via `wait_with_output` after exit
        // waits for pipe EOF; a grandchild inheriting stdout keeps
        // the pipe open after the tool exits, hanging the caller
        // past the timeout. The child's own output must still land.
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30 & echo 'true, false'; exit 3"])
            .stdout(std::process::Stdio::piped());
        let start = std::time::Instant::now();
        let out = output_with_timeout(cmd, std::time::Duration::from_secs(10))
            .expect("child exited, output expected");
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true, false");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "waited on grandchild stdout: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn output_with_timeout_drains_output_over_pipe_buffer() {
        // Regression: nothing drained stdout while polling, so a
        // tool emitting over the ~64 KiB pipe buffer blocked until
        // the deadline killed it and the query reported failure.
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "yes abcdefghij | head -c 200000"])
            .stdout(std::process::Stdio::piped());
        let out = output_with_timeout(cmd, std::time::Duration::from_secs(10))
            .expect("child exited, output expected");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 200_000);
    }

    /// Live smoke test for the direct `CGWindowListCreateImage` capture
    /// path. Without Screen Recording permission the API still returns
    /// a desktop-only image, so `None` is tolerated (CI/headless); a
    /// `Some` must have consistent dims and buffer length.
    #[test]
    fn capture_region_produces_rgb24() {
        let host = MacosHost::new();
        let Some(cap) = host.capture_screen_rgb24(Rect::new(0, 0, 64, 64)) else {
            return;
        };
        // 1 pixel per point: the 64x64 point rect must come back 64x64
        // pixels even on a Retina (2x) backing display.
        assert_eq!(cap.width, 64);
        assert_eq!(cap.height, 64);
        assert_eq!(
            cap.rgb24.len(),
            cap.width as usize * cap.height as usize * 3
        );
    }
}
