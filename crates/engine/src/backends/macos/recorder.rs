//! Input recorder tap: a `CGEventTap` listener that converts raw
//! `CGEvent`s into a minimal [`RecordedInputEvent`] stream.
//!
//! INTEGRATION POINT: `crate::recording` now exists — [`Recorder`]
//! implements the `InputRecorder` trait and platform backends feed it via
//! `on_key_event` / `on_mouse_move` / `on_mouse_button` / `on_mouse_wheel`.
//! The glue (UI or a `MacOsInputRecorder` adapter bead) should drain
//! [`MacInputRecorder::drain_events`] — typically on the UI thread — or
//! install [`MacInputRecorder::set_event_handler`] for per-event delivery
//! on the tap thread — and map each [`RecordedInputEvent`]:
//!
//! - `Key { vk, down }` -> `Recorder::on_key_event_macos` (the specified
//!   `MacInputRecorder` keyup-skip clears `_justResumed`)
//! - `UnmappedKey { key_up }` -> a just-resumed-clearing `Recorder` call
//!   that records NOTHING — the reference clears `_justResumed` on unmapped
//!   keyDown/flagsChanged before the `vk == 0` early return, and inside
//!   the keyup skip arm (see the variant docs for the exact contract)
//! - `Modifier { vk, down }` -> same (`RecordModifier` emits a plain
//!   KeyboardCommand; `flagsChanged` inference already done here)
//! - `MouseMove { x, y }` -> `Recorder::on_mouse_move`
//! - `MouseButton { button, down, x, y }` -> `Recorder::on_mouse_button`;
//!   `OtherMouse*` splits on `kCGMouseEventButtonNumber`: button 2 ->
//!   `Middle` (the reference's mapping), 3+ -> `Extra` ->
//!   `MouseEventCodes::Other(523/524)`, the inert `WM_XBUTTON*` codes
//!   Windows records (W4-M1 — the reference implementation mapped every
//!   `OtherMouse*` to `Middle`, making buttons 3+ live middle clicks)
//! - `Scroll { delta_y, delta_x }` -> `Recorder::on_macos_scroll`,
//!   which carries sub-notch remainders between events so a slow
//!   trackpad gesture of 1-line steps records as whole notches
//!   instead of zero-delta wheel commands
//!
//! Events injected by this process (playback) are filtered out via
//! [`is_injected_event`] — an improvement over the specified tap, which recorded
//! its own injected events.

use std::sync::{Arc, Mutex};

use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, EventField};

use crate::primitives::MouseEventCodes;

use super::input::{
    all_input_event_types, aux_control_key, is_injected_event, mac_keycode_to_vk, spawn_event_tap,
    InputTap, SYSDEFINED_EVENT_TYPE,
};

/// Mouse button identity for recorded events (macOS has no separate
/// "swapped buttons" concept — Left/Right are physical).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedMouseButton {
    Left,
    Right,
    Middle,
    /// Buttons beyond right/center — CG `kCGMouseEventButtonNumber` 3+
    /// (macOS "back/forward" etc.). `event_code` carries the Windows
    /// `WM_XBUTTONDOWN/UP` ids (523/524) that `MouseEventCodes::Other`
    /// records on Windows; `MouseCommand::process` ignores `Other`, so
    /// these record inertly instead of synthesizing Middle clicks.
    Extra,
}

impl RecordedMouseButton {
    /// Engine `MouseEventCodes` for a down/up transition (raw, unswapped —
    /// `RecordingMouse::create` applies the L/R swap).
    pub fn event_code(self, down: bool) -> MouseEventCodes {
        match (self, down) {
            (Self::Left, true) => MouseEventCodes::LeftButtonDown,
            (Self::Left, false) => MouseEventCodes::LeftButtonUp,
            (Self::Right, true) => MouseEventCodes::RightButtonDown,
            (Self::Right, false) => MouseEventCodes::RightButtonUp,
            (Self::Middle, true) => MouseEventCodes::MiddleButtonDown,
            (Self::Middle, false) => MouseEventCodes::MiddleButtonUp,
            // WM_XBUTTONDOWN = 523 / WM_XBUTTONUP = 524.
            (Self::Extra, true) => MouseEventCodes::Other(523),
            (Self::Extra, false) => MouseEventCodes::Other(524),
        }
    }
}

/// Scroll units per wheel notch for [`RecordedInputEvent::Scroll`]
/// — defined with the recording core that consumes it
/// (`Recorder::on_macos_scroll`).
pub use crate::recording::MACOS_SCROLL_UNITS_PER_NOTCH;

/// Minimal recorded-input vocabulary, decoupled from the (future)
/// `recording.rs` `InputEvent` type. `vk` fields are Windows VK codes,
/// matching the rest of the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedInputEvent {
    /// Non-modifier key down/up. `vk` is a Win32 VK code.
    Key { vk: i32, down: bool },
    /// Modifier (Shift/Ctrl/Option/Cmd) state change inferred from a
    /// `flagsChanged` event; `vk` is the mapped VK (left or right variant,
    /// like `MacKeyMap.MacKeyCodeToVk`).
    Modifier { vk: i32, down: bool },
    /// Absolute cursor position (global points).
    MouseMove { x: i32, y: i32 },
    /// Button down/up at absolute position `x`,`y` (global points).
    MouseButton {
        button: RecordedMouseButton,
        down: bool,
        x: i32,
        y: i32,
    },
    /// Scroll wheel. `delta_y` / `delta_x` are the raw
    /// `kCGScrollWheelEventDeltaAxis1` / `Axis2` values in scroll
    /// lines; feed both to `Recorder::on_macos_scroll`, which
    /// accumulates sub-notch remainders per axis and records
    /// whole notches with `UseCurrentPositionIgnoreXY` semantics
    /// (vertical `Wheel`, horizontal `HorizontalWheel`).
    Scroll { delta_y: i32, delta_x: i32 },
    /// Keyboard event whose macOS keycode has no VK mapping
    /// (`mac_keycode_to_vk` returned `None`, including keycodes outside
    /// the `u16` range — the specified `(int)` cast simply fails the
    /// `MacKeyMap` lookup the same way).
    ///
    /// The reference `MacInputRecorder.OnEvent` does NOT drop these before
    /// touching `_justResumed`:
    /// - case 10 (keyDown): `_justResumed = false` runs BEFORE
    ///   `RecordKey` early-returns on `vk == 0`;
    /// - case 12 (flagsChanged): `_justResumed = false` runs BEFORE
    ///   `RecordModifier` early-returns on `vk == 0`;
    /// - case 11 (keyUp): the `_justResumed || _commands.Count == 0`
    ///   skip arm clears `_justResumed` BEFORE `RecordKey`'s `vk == 0`
    ///   return (when the list is non-empty and not just-resumed the
    ///   reference records nothing either way).
    ///
    /// No command and NO delay (`AddDelay` sits after the `vk == 0`
    /// return) is ever recorded for an unmapped key — the ONLY
    /// observable effect is the `just_resumed` bookkeeping, which the
    /// `Recorder` owns. The consumer MUST therefore route this variant
    /// to a just-resumed-clearing `Recorder` call behind the same gates
    /// as `OnEvent` (`recording && !paused && EnableKeyboardRecording`
    /// — i.e. `Recorder::accepts_events` + `enable_keyboard_recording`)
    /// rather than to `on_key_event_macos`/`on_macos_modifier_event`,
    /// both of which would record a phantom `key_code == 0` command.
    ///
    /// `key_up` selects the reference's case-11 semantics (clear
    /// `just_resumed` only when it is set or the command list is
    /// empty); `false` covers BOTH keyDown and flagsChanged, whose
    /// `_justResumed = false` effect is identical. Wired: the
    /// consumer routes this variant to `Recorder::
    /// on_macos_unmapped_key` (record_play.rs) under the
    /// `accepts_events` + `EnableKeyboardRecording` gates — a
    /// clear-only entry point that records no command/delay.
    UnmappedKey { key_up: bool },
}

/// CGEventFlags bit for a modifier VK. Left and right variants share the
/// same flag bit (the engine's `HotkeyModifiers` has no left/right
/// distinction anyway).
fn modifier_flag_for_vk(vk: i32) -> Option<CGEventFlags> {
    match vk {
        0xA0 | 0xA1 => Some(CGEventFlags::CGEventFlagShift),
        0xA2 | 0xA3 => Some(CGEventFlags::CGEventFlagControl),
        0xA4 | 0xA5 => Some(CGEventFlags::CGEventFlagAlternate),
        0x5B | 0x5C => Some(CGEventFlags::CGEventFlagCommand),
        _ => None,
    }
}

/// Side-blind `CGEventFlags` bit for a modifier KEYCODE (left and right
/// variants share the flag). Used by [`ModifierTracker`] to reconcile
/// its per-keycode hold set against the aggregate flags.
fn modifier_side_flag_for_keycode(keycode: u16) -> Option<CGEventFlags> {
    match keycode {
        0x38 | 0x3C => Some(CGEventFlags::CGEventFlagShift),
        0x3B | 0x3E => Some(CGEventFlags::CGEventFlagControl),
        0x3A | 0x3D => Some(CGEventFlags::CGEventFlagAlternate),
        0x37 | 0x36 => Some(CGEventFlags::CGEventFlagCommand),
        _ => None,
    }
}

/// Per-keycode modifier hold state for `flagsChanged` down/up
/// inference.
///
/// A `flagsChanged` event carries no direction bit, and `CGEventFlags`
/// is SIDE-BLIND: releasing left Shift while right Shift stays held
/// still reports `CGEventFlagShift`, so flag-membership alone records
/// `down: true` for the release. Each `flagsChanged` does, however,
/// toggle exactly ONE physical modifier — identified by the event's
/// `kCGKeyboardEventKeycode` — so tracking which keycodes are currently
/// held gives the correct per-key direction even when both variants of
/// a side are down.
///
/// Limitation: state is learned from observed events only. If recording
/// starts while BOTH variants of a side are already held, releasing
/// one still reports the side flag set, so that first `flagsChanged`
/// is indistinguishable from a press and is mis-inferred; the flag
/// reconciliation in [`Self::transition`] bounds the damage by
/// dropping stale entries once the side's flag bit clears. The
/// common single-holder case is exact: a release that clears the
/// side flag cannot be a press, however the tracker learned state.
#[derive(Default)]
struct ModifierTracker {
    held: std::collections::HashSet<u16>,
}

impl ModifierTracker {
    /// Record a `flagsChanged` for `keycode` (whose side flag is
    /// `side_flag`) and return whether that key is now DOWN.
    fn transition(&mut self, keycode: u16, side_flag: CGEventFlags, flags: CGEventFlags) -> bool {
        let was_held = self.held.remove(&keycode);
        // A press sets the side flag, so a `flagsChanged` with
        // the flag clear is a release even when the tracker
        // never saw the press (recording started mid-hold, or
        // the press was missed): inferring a press there
        // records a modifier down that stays held for the
        // rest of the macro, and inverts the next genuine
        // pair. With the flag set, the per-keycode hold set
        // decides, as before.
        let down = !was_held && flags.contains(side_flag);
        if down {
            self.held.insert(keycode);
        }
        // Reconcile with the side-blind flag: if the side's flag bit is
        // now clear, NO keycode of that side can still be held — purge
        // stale entries left by a missed press/release or a recording
        // start mid-hold.
        if !flags.contains(side_flag) {
            self.held
                .retain(|&kc| modifier_side_flag_for_keycode(kc) != Some(side_flag));
        }
        down
    }
}

fn convert_event(
    etype: CGEventType,
    event: &CGEvent,
    modifiers: &mut ModifierTracker,
) -> Option<RecordedInputEvent> {
    let pos = event.location();
    // Volume/media keys arrive only as aux-control system-defined
    // events, never keyDown/keyUp — without this arm they silently
    // never recorded. A mapped button records as its VK (the same
    // VK playback injects; held-key repeats record as further
    // downs, like repeated keyDowns); an aux button with no VK
    // (brightness, eject, …) takes the unmapped-key path so the
    // just-resumed bookkeeping still clears. Other system-defined
    // subtypes are not input and record nothing.
    if etype as u32 == SYSDEFINED_EVENT_TYPE {
        let aux = aux_control_key(event)?;
        return Some(match aux.vk {
            Some(vk) => RecordedInputEvent::Key { vk, down: aux.down },
            None => RecordedInputEvent::UnmappedKey { key_up: !aux.down },
        });
    }
    match etype {
        CGEventType::KeyDown | CGEventType::KeyUp => {
            let key_up = matches!(etype, CGEventType::KeyUp);
            // `as u16` would alias keycodes >= 65536 onto valid ones —
            // same guard as the hotkey path in `mod.rs`. Out-of-range
            // AND unmapped keycodes both take the reference's `vk == 0`
            // path: `OnEvent` still clears `_justResumed` first, so
            // emit `UnmappedKey` instead of dropping the event.
            let vk =
                u16::try_from(event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE))
                    .ok()
                    .and_then(mac_keycode_to_vk);
            match vk {
                Some(vk) => Some(RecordedInputEvent::Key { vk, down: !key_up }),
                None => Some(RecordedInputEvent::UnmappedKey { key_up }),
            }
        }
        CGEventType::FlagsChanged => {
            // flagsChanged carries no down/up. The event's keycode
            // identifies which physical modifier toggled; `modifiers`
            // tracks per-keycode hold state so releasing one of two
            // held same-side modifiers still records down:false (raw
            // CGEventFlags membership alone is side-blind and would
            // report down:true).
            let keycode =
                u16::try_from(event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE))
                    .ok();
            let vk = keycode.and_then(mac_keycode_to_vk);
            let Some(vk) = vk else {
                // Reference case 12 clears `_justResumed` BEFORE
                // `RecordModifier` returns on `vk == 0`.
                return Some(RecordedInputEvent::UnmappedKey { key_up: false });
            };
            // Reference `IsModifierDown` defaults `false` for unmapped
            // keycodes (e.g. Caps Lock) — a `flagsChanged` there records
            // a KeyUp, not a dropped event.
            let down = match modifier_flag_for_vk(vk) {
                Some(flag) => match keycode {
                    Some(kc) => modifiers.transition(kc, flag, event.get_flags()),
                    None => false,
                },
                None => false,
            };
            Some(RecordedInputEvent::Modifier { vk, down })
        }
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => Some(RecordedInputEvent::MouseMove {
            x: pos.x.round_ties_even() as i32,
            y: pos.y.round_ties_even() as i32,
        }),
        CGEventType::LeftMouseDown | CGEventType::LeftMouseUp => {
            Some(RecordedInputEvent::MouseButton {
                button: RecordedMouseButton::Left,
                down: matches!(etype, CGEventType::LeftMouseDown),
                x: pos.x.round_ties_even() as i32,
                y: pos.y.round_ties_even() as i32,
            })
        }
        CGEventType::RightMouseDown | CGEventType::RightMouseUp => {
            Some(RecordedInputEvent::MouseButton {
                button: RecordedMouseButton::Right,
                down: matches!(etype, CGEventType::RightMouseDown),
                x: pos.x.round_ties_even() as i32,
                y: pos.y.round_ties_even() as i32,
            })
        }
        CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
            // CG delivers every non-left/right button through
            // `OtherMouse*`; `kCGMouseEventButtonNumber` identifies it
            // (0 left / 1 right / 2 center / 3+ extras — the first two
            // shouldn't occur here but are mapped defensively). Button
            // 2 keeps the reference's unconditional Middle mapping; 3+
            // record as `Extra` -> `MouseEventCodes::Other(523/524)`,
            // matching the Windows backend's inert `WM_XBUTTON*`
            // recording instead of the reference implementation's live Middle
            // clicks (W4-M1).
            let button_number =
                event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            let button = match button_number {
                0 => RecordedMouseButton::Left,
                1 => RecordedMouseButton::Right,
                2 => RecordedMouseButton::Middle,
                _ => RecordedMouseButton::Extra,
            };
            Some(RecordedInputEvent::MouseButton {
                button,
                down: matches!(etype, CGEventType::OtherMouseDown),
                x: pos.x.round_ties_even() as i32,
                y: pos.y.round_ties_even() as i32,
            })
        }
        CGEventType::ScrollWheel => {
            // Both axes: a purely horizontal scroll must record too
            // (the consumer emits a HorizontalWheel command for
            // `delta_x`), like the other platform recorders.
            let delta_y =
                event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1);
            let delta_x =
                event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2);
            let (delta_y, delta_x) =
                crate::backends::macos_pure::recorded_scroll_deltas(delta_y, delta_x)?;
            Some(RecordedInputEvent::Scroll { delta_y, delta_x })
        }
        _ => None,
    }
}

/// RAII recorder: starts a `CGEventTap` on creation-via-`start`, buffers
/// converted events, `stop()` (or drop) tears the tap down.
///
/// Requires Accessibility + Input Monitoring permission; `start` returns
/// `false` when the tap cannot be created.
pub struct MacInputRecorder {
    tap: Option<InputTap>,
    events: Arc<Mutex<Vec<RecordedInputEvent>>>,
    /// Optional per-event sink installed via [`Self::set_event_handler`].
    /// When set it replaces the `events` buffer — the handler runs on the
    /// tap's runloop thread, so it must be cheap; `Send + Sync` because
    /// the tap callback is shared.
    handler: Option<Arc<dyn Fn(RecordedInputEvent) + Send + Sync>>,
}

impl MacInputRecorder {
    pub fn new() -> Self {
        Self {
            tap: None,
            events: Arc::new(Mutex::new(Vec::new())),
            handler: None,
        }
    }

    /// Route each converted event to `handler` instead of buffering it for
    /// [`Self::drain_events`]. Call before `start`; in handler mode
    /// `drain_events` always returns empty.
    pub fn set_event_handler(
        &mut self,
        handler: impl Fn(RecordedInputEvent) + Send + Sync + 'static,
    ) {
        self.handler = Some(Arc::new(handler));
    }

    /// Start recording. Returns `false` on permission failure.
    pub fn start(&mut self) -> bool {
        if self.tap.is_some() {
            return true;
        }
        // Drain-mode buffer: events buffered by a previous session's
        // `drain_events`-less teardown would otherwise leak into the
        // next session's first drain.
        if let Ok(mut buf) = self.events.lock() {
            buf.clear();
        }
        let events = Arc::clone(&self.events);
        let handler = self.handler.clone();
        // Per-keycode modifier hold state for flagsChanged direction
        // inference (see `ModifierTracker`). Lives for the tap's
        // lifetime; `start` clears the event buffer but NOT this —
        // held-state learned before a stop/start gap is reconciled
        // against flags on the next transition.
        let mut modifiers = ModifierTracker::default();
        match spawn_event_tap(all_input_event_types(), move |etype, event| {
            if is_injected_event(event) {
                return true;
            }
            if let Some(ev) = convert_event(etype, event, &mut modifiers) {
                if let Some(handler) = &handler {
                    handler(ev);
                } else if let Ok(mut buf) = events.lock() {
                    buf.push(ev);
                }
            }
            true
        }) {
            Ok(tap) => {
                self.tap = Some(tap);
                true
            }
            Err(_) => false,
        }
    }

    /// Drain buffered events (order preserved).
    pub fn drain_events(&self) -> Vec<RecordedInputEvent> {
        self.events
            .lock()
            .map(|mut buf| std::mem::take(&mut *buf))
            .unwrap_or_default()
    }

    pub fn stop(&mut self) {
        if let Some(tap) = self.tap.take() {
            tap.stop(); // stops the runloop and joins the listener thread.
        }
    }
}

impl Default for MacInputRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MacInputRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_flag_map() {
        assert_eq!(
            modifier_flag_for_vk(0xA0),
            Some(CGEventFlags::CGEventFlagShift)
        );
        assert_eq!(
            modifier_flag_for_vk(0xA1),
            Some(CGEventFlags::CGEventFlagShift)
        );
        assert_eq!(
            modifier_flag_for_vk(0xA2),
            Some(CGEventFlags::CGEventFlagControl)
        );
        assert_eq!(
            modifier_flag_for_vk(0xA3),
            Some(CGEventFlags::CGEventFlagControl)
        );
        assert_eq!(
            modifier_flag_for_vk(0xA4),
            Some(CGEventFlags::CGEventFlagAlternate)
        );
        assert_eq!(
            modifier_flag_for_vk(0xA5),
            Some(CGEventFlags::CGEventFlagAlternate)
        );
        assert_eq!(
            modifier_flag_for_vk(0x5B),
            Some(CGEventFlags::CGEventFlagCommand)
        );
        assert_eq!(
            modifier_flag_for_vk(0x5C),
            Some(CGEventFlags::CGEventFlagCommand)
        );
        assert_eq!(modifier_flag_for_vk(0x41), None);
    }

    #[test]
    fn modifier_tracker_same_side_pairs() {
        // kVK_LeftShift=0x38, kVK_RightShift=0x3C share the side-blind
        // Shift flag. Pressing both then releasing one must report
        // down:false for the release even though the flag stays set.
        let mut t = ModifierTracker::default();
        let shift = CGEventFlags::CGEventFlagShift;
        // Press LShift (flags now contain Shift).
        assert!(t.transition(0x38, shift, shift));
        // Press RShift while LShift held.
        assert!(t.transition(0x3C, shift, shift));
        // Release LShift: flag STILL set (RShift held) — tracker must
        // still say down:false because 0x38 toggled off.
        assert!(!t.transition(0x38, shift, shift));
        // Release RShift: flag clears, purge runs, down:false.
        assert!(!t.transition(0x3C, shift, CGEventFlags::empty()));
        // Fresh press reports down:true again.
        assert!(t.transition(0x38, shift, shift));
    }

    #[test]
    fn modifier_tracker_purges_stale_entries_when_flag_clears() {
        // Simulate a missed press: RShift recorded as held, then a
        // LShift release arrives with NO shift flag set — stale RShift
        // entry must be purged so its next flagsChanged isn't inverted.
        let mut t = ModifierTracker::default();
        let shift = CGEventFlags::CGEventFlagShift;
        assert!(t.transition(0x3C, shift, shift)); // "press" RShift
        assert!(t.held.contains(&0x3C));
        // LShift release with the flag clear: a press would have
        // set the flag, so this is a release of a press the
        // tracker never saw — down:false, and the purge must
        // drop the stale 0x3C entry.
        assert!(!t.transition(0x38, shift, CGEventFlags::empty()));
        assert!(!t.held.contains(&0x3C));
        assert!(!t.held.contains(&0x38));
    }

    #[test]
    fn modifier_tracker_start_mid_hold_release_is_not_a_press() {
        // Recording starts while LShift is already held (the
        // start hotkey's modifier, say): its release is the
        // first flagsChanged the tracker sees, with the Shift
        // flag now clear. Inferring a press there records a
        // modifier down that stays held for the rest of the
        // macro, and the next genuine press then records as
        // its release. The clear flag proves it is a release;
        // the following genuine pair must record whole.
        let mut t = ModifierTracker::default();
        let shift = CGEventFlags::CGEventFlagShift;
        assert!(!t.transition(0x38, shift, CGEventFlags::empty()));
        assert!(t.transition(0x38, shift, shift));
        assert!(!t.transition(0x38, shift, CGEventFlags::empty()));
    }

    #[test]
    fn drain_empty_recorder() {
        let rec = MacInputRecorder::new();
        assert!(rec.drain_events().is_empty());
    }

    /// `start()` is idempotent: a second call while the tap is installed
    /// must early-return WITHOUT clearing the buffered event list or
    /// spawning a second tap (the buffer-clear exists only for the
    /// first real start).
    #[test]
    fn double_start_preserves_buffered_events() {
        let mut rec = MacInputRecorder::new();
        if !rec.start() {
            // No Accessibility/Input Monitoring permission on this host —
            // `spawn_event_tap` failed so `tap` is still `None` and the
            // early-return path is unreachable; nothing to assert.
            return;
        }
        // Seed the drain buffer the way tap delivery would leave it.
        rec.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::MouseMove { x: 7, y: 9 });
        // Second start returns true immediately and must not wipe it.
        assert!(rec.start());
        assert_eq!(
            rec.drain_events(),
            vec![RecordedInputEvent::MouseMove { x: 7, y: 9 }]
        );
        rec.stop();
        // After stop() the tap is gone, so a fresh start() takes the
        // real spawn path again (and re-clears the buffer) — assert it
        // doesn't panic and reports the spawn result honestly.
        let _ = rec.start();
        rec.stop();
    }

    #[test]
    fn extra_button_maps_to_xbutton_message_ids() {
        assert_eq!(
            RecordedMouseButton::Extra.event_code(true),
            MouseEventCodes::Other(523)
        );
        assert_eq!(
            RecordedMouseButton::Extra.event_code(false),
            MouseEventCodes::Other(524)
        );
        // .mcr round-trip: `name()` renders the decimal discriminant and
        // `from_event_name` parses it back to the same `Other` code.
        assert_eq!(
            MouseEventCodes::from_event_name("523").unwrap(),
            MouseEventCodes::Other(523)
        );
    }
}
