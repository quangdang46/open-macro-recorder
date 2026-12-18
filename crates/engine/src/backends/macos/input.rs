//! Low-level macOS input primitives: VK<->macOS keycode mapping (implementation of
//! the specification), `CGEvent` injection, `CGEventTap` listeners and the
//! `MacHotkeyManager` chord conversion (`spawn_hotkey_tap`).
//!
//! Unlike the enigo spike path, everything here posts `CGEvent`s directly —
//! the same mechanism as the specified `MacOSBackend`. `CGEventPost`,
//! `CGWarpMouseCursorPosition` and `CGEventCreate*` are thread-safe and do
//! NOT require the main thread (the enigo SIGTRAP was an enigo/HIToolbox
//! layout lookup, not a CoreGraphics restriction), so no UI-thread dispatch
//! is needed. The only thread-affine piece is the `CGEventTap` listener,
//! which runs its own `CFRunLoop` on a dedicated thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use core_foundation::base::TCFType;
use core_foundation::mach_port::CFMachPortRef;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop, CFRunLoopWakeUp};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType, CGMouseButton, CallbackResult, EventField,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

use crate::backends::macos_pure::{parse_aux_control_data1, AuxControlKey, MacMoveKind};
use crate::primitives::{HotkeyModifiers, KeyboardEventType, MouseEventCodes};

/// Marker written into `kCGEventSourceUserData` on every event we inject.
/// The event tap (see [`spawn_event_tap`]) can skip events carrying it so
/// the recorder never records playback's own synthetic input — the macOS
/// equivalent of the specified injected-event policy.
pub const INJECTED_EVENT_MARKER: i64 = 0x4f52_4356_544d_0001; // "ORCVTM\0\1"

fn event_source() -> Option<CGEventSource> {
    CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()
}

fn stamp_injected(event: &CGEvent) {
    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_EVENT_MARKER);
}

/// True when `event` was posted by this process's injector.
pub fn is_injected_event(event: &CGEvent) -> bool {
    event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == INJECTED_EVENT_MARKER
}

// ---------------------------------------------------------------- cursor --

/// Current cursor position in global display points (top-left origin),
/// matching `CGEventGetLocation` semantics used by the specified backend.
pub fn cursor_pos() -> Option<(i32, i32)> {
    let source = event_source()?;
    let event = CGEvent::new(source).ok()?;
    let p = event.location();
    Some((p.x.round_ties_even() as i32, p.y.round_ties_even() as i32))
}

/// `CGWarpMouseCursorPosition` — moves the cursor without posting events.
pub fn warp_cursor(x: i32, y: i32) -> bool {
    CGDisplay::warp_mouse_cursor_position(CGPoint::new(x as f64, y as f64)).is_ok()
}

// ------------------------------------------------------------ injection --

fn mouse_event_kind(code: MouseEventCodes) -> Option<(CGEventType, CGMouseButton)> {
    Some(match code {
        MouseEventCodes::LeftButtonDown => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        MouseEventCodes::LeftButtonUp => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        MouseEventCodes::RightButtonDown => (CGEventType::RightMouseDown, CGMouseButton::Right),
        MouseEventCodes::RightButtonUp => (CGEventType::RightMouseUp, CGMouseButton::Right),
        MouseEventCodes::MiddleButtonDown => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        MouseEventCodes::MiddleButtonUp => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        MouseEventCodes::Move => (CGEventType::MouseMoved, CGMouseButton::Left),
        _ => return None,
    })
}

/// Post the mouse-motion event for a cursor move to `(x, y)`. A warp
/// alone generates no event, so without this a `Move` command never
/// produces hover motion and a drag (button down, moves, button up)
/// never produces dragged events — apps tracking either see only the
/// endpoints. `kind`/`click_state` come from the host's
/// `MacMouseTracker`: dragged with the held press's count while a
/// button is down, plain moved otherwise.
pub fn post_mouse_move(x: i32, y: i32, kind: MacMoveKind, click_state: i64) -> bool {
    let Some(source) = event_source() else {
        return false;
    };
    let (event_type, button) = match kind {
        MacMoveKind::Moved => (CGEventType::MouseMoved, CGMouseButton::Left),
        MacMoveKind::LeftDragged => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
        MacMoveKind::RightDragged => (CGEventType::RightMouseDragged, CGMouseButton::Right),
        MacMoveKind::OtherDragged => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
    };
    let Ok(event) =
        CGEvent::new_mouse_event(source, event_type, CGPoint::new(x as f64, y as f64), button)
    else {
        return false;
    };
    event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    stamp_injected(&event);
    event.post(CGEventTapLocation::HID);
    true
}

/// Post a mouse button (or move) event at `pos` — the cursor
/// position the caller just queried, so the posted point and the
/// click-state tracker's anchor are the same reading. Querying
/// again here could disagree with the tracker (cursor moved
/// between the two reads) and hid a failed query behind a silent
/// `false` the caller ignored.
/// `delta` is in WHEEL_DELTA (120) units; wheel deltas are converted
/// to scroll lines (`round(delta / 120 * 3)`). `click_state` is the
/// multi-click count from the host's `MacMouseTracker` — the window
/// server does not derive it for posted events, so an unstamped
/// second rapid click would still report a click count of 1 and
/// never register as a double-click. `HorizontalWheel` scrolls the
/// horizontal axis (`wheel2`).
pub fn post_mouse_button(
    code: MouseEventCodes,
    delta: i32,
    click_state: Option<i64>,
    pos: (i32, i32),
) -> bool {
    let Some(source) = event_source() else {
        return false;
    };
    let point = CGPoint::new(pos.0 as f64, pos.1 as f64);

    match code {
        MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel => {
            // ~3 lines per notch, same conversion as the specified backend.
            let lines = ((delta as f64) / 120.0 * 3.0).round_ties_even() as i32;
            if lines == 0 {
                return true;
            }
            // wheel1 = vertical, wheel2 = horizontal.
            let (w1, w2) = if code == MouseEventCodes::Wheel {
                (lines, 0)
            } else {
                (0, lines)
            };
            let Ok(event) = CGEvent::new_scroll_event(
                source,
                core_graphics::event::ScrollEventUnit::LINE,
                2,
                w1,
                w2,
                0,
            ) else {
                return false;
            };
            event.set_location(point);
            stamp_injected(&event);
            event.post(CGEventTapLocation::HID);
            return true;
        }
        _ => {}
    }

    let Some((event_type, button)) = mouse_event_kind(code) else {
        return false;
    };
    let Ok(event) = CGEvent::new_mouse_event(source, event_type, point, button) else {
        return false;
    };
    if let Some(click_state) = click_state {
        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    }
    stamp_injected(&event);
    event.post(CGEventTapLocation::HID);
    true
}

/// Inject a key event. `vk` is a Windows virtual-key code; unmapped codes
/// are ignored (`VkToMacKeyCode < 0 -> return`).
///
/// `KeyPress` is expanded to a down+up CGEvent pair: the engine's
/// `KeyboardCommand` port already expands KeyPress before calling, so
/// this is unreachable today — but `event_type != KeyUp` mapping it to
/// key-DOWN only would leave the key stuck (w2-backend-semantics 1.2 /
/// bead `open-recorder-rs-qa3`). No delay between the pair; the command
/// layer owns the specified `PauseExecution(100)` gap.
pub fn post_key(vk: i32, event_type: KeyboardEventType) -> bool {
    // Media/volume VKs have no macOS keycode: physical media keys
    // arrive as NX_SYSDEFINED aux-control events, so inject that
    // shape instead of a keyboard event.
    if let Some(nx_keytype) = vk_to_nx_keytype(vk) {
        return post_media_key(nx_keytype, event_type);
    }
    let Some(keycode) = vk_to_mac_keycode(vk) else {
        return false;
    };
    let Some(source) = event_source() else {
        return false;
    };
    if event_type == KeyboardEventType::KeyPress {
        for down in [true, false] {
            let Ok(event) = CGEvent::new_keyboard_event(source.clone(), keycode, down) else {
                return false;
            };
            stamp_injected(&event);
            event.post(CGEventTapLocation::HID);
        }
        return true;
    }
    let Ok(event) =
        CGEvent::new_keyboard_event(source, keycode, event_type != KeyboardEventType::KeyUp)
    else {
        return false;
    };
    stamp_injected(&event);
    event.post(CGEventTapLocation::HID);
    true
}

/// Windows media/volume VK -> IOKit `NX_KEYTYPE_*` aux-control code.
/// The table lives in `macos_pure` (with its reverse,
/// `parse_aux_control_data1`) so both directions are unit-testable
/// off macOS.
pub fn vk_to_nx_keytype(vk: i32) -> Option<i64> {
    crate::backends::macos_pure::vk_to_nx_keytype(vk)
}

/// Raw `CGEventType` value for system-defined events
/// (`NX_SYSDEFINED`); core-graphics has no variant for it.
pub const SYSDEFINED_EVENT_TYPE: u32 = 14;

/// `CGEventType` for [`SYSDEFINED_EVENT_TYPE`], for tap masks.
fn sysdefined_event_type() -> CGEventType {
    // SAFETY: CGEventType is repr(u32) and 14 is the documented
    // system-defined type; core-graphics simply has no variant
    // for it.
    unsafe { std::mem::transmute::<u32, CGEventType>(SYSDEFINED_EVENT_TYPE) }
}

/// CGEventField carrying the event subtype (99) and, for
/// aux-control events, the packed button state in `data1` (149).
const EVENT_FIELD_SUBTYPE: u32 = 99;
const EVENT_FIELD_DATA1: u32 = 149;
/// `NX_SUBTYPE_AUX_CONTROL_BUTTONS`: volume/media/brightness keys.
const AUX_CONTROL_SUBTYPE: i64 = 8;

/// Decode a system-defined event as an aux-control button
/// transition. `None` for other system-defined subtypes and for
/// malformed button states — callers let those pass untouched.
pub fn aux_control_key(event: &CGEvent) -> Option<AuxControlKey> {
    if event.get_integer_value_field(EVENT_FIELD_SUBTYPE) != AUX_CONTROL_SUBTYPE {
        return None;
    }
    parse_aux_control_data1(event.get_integer_value_field(EVENT_FIELD_DATA1))
}

/// Post one NX_SYSDEFINED aux-control event (type 14, subtype 8 =
/// NX_SUBTYPE_AUX_CONTROL_BUTTONS). The key identity rides in the
/// data1 field (CGEventField 149): NX_KEYTYPE in the high word,
/// 0x0A00 for down / 0x0B00 for up in the low word — the same
/// encoding a physical media key produces. `KeyPress` expands to a
/// down+up pair like [`post_key`].
fn post_media_key(nx_keytype: i64, event_type: KeyboardEventType) -> bool {
    let Some(source) = event_source() else {
        return false;
    };
    let states: &[bool] = match event_type {
        KeyboardEventType::KeyPress => &[true, false],
        KeyboardEventType::KeyUp => &[false],
        _ => &[true],
    };
    for &down in states {
        let Ok(event) = CGEvent::new(source.clone()) else {
            return false;
        };
        // set_type forwards the raw value to CGEventSetType.
        event.set_type(sysdefined_event_type());
        event.set_integer_value_field(EVENT_FIELD_SUBTYPE, AUX_CONTROL_SUBTYPE);
        let data1 = (nx_keytype << 16) | if down { 0x0A00 } else { 0x0B00 };
        event.set_integer_value_field(EVENT_FIELD_DATA1, data1);
        event.set_flags(CGEventFlags::from_bits_truncate(if down {
            0x0A00
        } else {
            0x0B00
        }));
        stamp_injected(&event);
        event.post(CGEventTapLocation::HID);
    }
    true
}

// ------------------------------------------------------- VK <-> keycode --
// Port of the specification (ANSI layout). Values are macOS `kVK_*` virtual
// keycodes (u16), identical to `core_graphics::event::KeyCode` constants.

/// VK code -> macOS virtual keycode. `None` when unmapped (C# returns -1).
pub fn vk_to_mac_keycode(vk: i32) -> Option<u16> {
    let kc = match vk {
        // Modifiers — left/right collapse mostly like the specified table;
        // VK_RWIN is the exception (maps to kVK_RightCommand, not the
        // collapsed kVK_Command) so right-Command playback is physical.
        0xA0 | 0x10 => 0x38, // VK_LSHIFT / VK_SHIFT -> kVK_Shift
        0xA1 => 0x3C,        // VK_RSHIFT -> kVK_RightShift
        0xA2 | 0x11 => 0x3B, // VK_LCONTROL / VK_CONTROL -> kVK_Control
        0xA3 => 0x3E,        // VK_RCONTROL -> kVK_RightControl
        0xA4 | 0x12 => 0x3A, // VK_LMENU / VK_MENU -> kVK_Option
        0xA5 => 0x3D,        // VK_RMENU -> kVK_RightOption
        0x5B => 0x37,        // VK_LWIN -> kVK_Command (left)
        0x5C => 0x36,        // VK_RWIN -> kVK_RightCommand (divergence: C# collapsed both to 0x37)
        // Misc keys.
        0x08 => 0x33, // Backspace -> kVK_Delete (backspace key)
        0x09 => 0x30, // Tab
        0x0D => 0x24, // Enter -> kVK_Return
        0x1B => 0x35, // Escape
        0x20 => 0x31, // Space
        0x21 => 0x74, // PageUp
        0x22 => 0x79, // PageDown
        0x23 => 0x77, // End
        0x24 => 0x73, // Home
        0x25 => 0x7B, // Left
        0x26 => 0x7E, // Up
        0x27 => 0x7C, // Right
        0x28 => 0x7D, // Down
        0x2E => 0x75, // VK_DELETE (Del) -> kVK_ForwardDelete
        // VK_INSERT: Mac keyboards have no Insert key; the Help key
        // (kVK_Help) occupies the Insert position on extended
        // keyboards, so inject that physical key. VK_PAUSE already
        // aliases the same keycode (see below) — the reverse map
        // keeps Pause as the canonical recording identity.
        0x2D => 0x72, // VK_INSERT -> kVK_Help (Insert position)
        0x14 => 0x39, // CapsLock
        // VK_NUMLOCK: the keypad Clear key is the NumLock position
        // on Mac extended keyboards; VK_CLEAR aliases it too and
        // stays the reverse map's canonical identity.
        0x90 => 0x47, // VK_NUMLOCK -> kVK_ANSI_KeypadClear
        // VK_APPS (Menu key) has no Mac equivalent and stays
        // unmapped rather than aliasing Command/Control.
        0x0C => 0x47, // VK_CLEAR -> kVK_ANSI_KeypadClear
        0x13 => 0x72, // VK_PAUSE -> kVK_Help
        // VK_HELP is that same physical Help key by its own name;
        // without this arm a Help key command (reachable by name in
        // the key table) was silently dropped on playback while
        // Pause/Insert injected the key fine.
        0x2F => 0x72, // VK_HELP -> kVK_Help
        // VK_KANA (Kana/Hangul toggle): JIS keyboards carry a
        // dedicated Kana key; recording it already had a VK
        // identity on the other backends, playback dropped it here.
        0x15 => 0x68, // VK_KANA -> kVK_JIS_Kana
        // Digits 0-9 (VK 0x30..=0x39).
        0x30 => 0x1D,
        0x31 => 0x12,
        0x32 => 0x13,
        0x33 => 0x14,
        0x34 => 0x15,
        0x35 => 0x17,
        0x36 => 0x16,
        0x37 => 0x1A,
        0x38 => 0x1C,
        0x39 => 0x19,
        // Numpad.
        0x60 => 0x52, // NumPad0
        0x61 => 0x53,
        0x62 => 0x54,
        0x63 => 0x55,
        0x64 => 0x56,
        0x65 => 0x57,
        0x66 => 0x58,
        0x67 => 0x59,
        0x68 => 0x5B,
        0x69 => 0x5C,
        0x6A => 0x43, // Multiply -> kVK_ANSI_KeypadMultiply (was wrongly 0x5D = JIS Yen)
        0x6B => 0x45, // Add -> kVK_ANSI_KeypadPlus
        // VK_SEPARATOR is the numpad comma key (not a "Break" key):
        // JIS keypads carry it as kVK_JIS_KeypadComma, the same
        // physical key the Linux backend injects as KP_Separator.
        0x6C => 0x5F, // Separator -> kVK_JIS_KeypadComma
        0x6D => 0x4E, // Subtract -> kVK_ANSI_KeypadMinus
        0x6E => 0x41, // Decimal -> kVK_ANSI_KeypadDecimal
        0x6F => 0x4B, // Divide -> kVK_ANSI_KeypadDivide
        // Letters A-Z (VK 0x41..=0x5A).
        0x41 => 0x00,
        0x42 => 0x0B,
        0x43 => 0x08,
        0x44 => 0x02,
        0x45 => 0x0E,
        0x46 => 0x03,
        0x47 => 0x05,
        0x48 => 0x04,
        0x49 => 0x22,
        0x4A => 0x26,
        0x4B => 0x28,
        0x4C => 0x25,
        0x4D => 0x2E,
        0x4E => 0x2D,
        0x4F => 0x1F,
        0x50 => 0x23,
        0x51 => 0x0C,
        0x52 => 0x0F,
        0x53 => 0x01,
        0x54 => 0x11,
        0x55 => 0x20,
        0x56 => 0x09,
        0x57 => 0x0D,
        0x58 => 0x07,
        0x59 => 0x10,
        0x5A => 0x06,
        // OEM keys.
        0xBA => 0x29, // ;
        0xBB => 0x18, // =
        0xBC => 0x2B, // ,
        0xBD => 0x1B, // -
        0xBE => 0x2F, // .
        0xBF => 0x2C, // /
        0xC0 => 0x32, // `
        0xDB => 0x21, // [
        0xDC => 0x2A, // backslash
        0xDD => 0x1E, // ]
        0xDE => 0x27, // '
        0xE2 => 0x0A, // VK_OEM_102 (extra ISO key) -> kVK_ISO_Section
        _ => {
            // F-keys VK_F1..F20 (0x70..=0x83) -> ANSI kVK_F* table.
            if (0x70..=0x83).contains(&vk) {
                // kVK codes for F1..F20 (verified against
                // core_graphics::event::KeyCode / kVK_* constants).
                const F_CODES: [u16; 20] = [
                    0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, // F1..F10
                    0x67, 0x6F, 0x69, 0x6B, 0x71, 0x6A, 0x40, 0x4F, 0x50, 0x5A, // F11..F20
                ];
                return F_CODES.get((vk - 0x70) as usize).copied();
            }
            return None;
        }
    };
    Some(kc)
}

/// macOS virtual keycode -> VK code. Reverse of [`vk_to_mac_keycode`] with
/// the specified `MacToVk` first-wins rule (e.g. kVK_Shift -> VK_LSHIFT). `None`
/// when unmapped (C# returns 0).
pub fn mac_keycode_to_vk(keycode: u16) -> Option<i32> {
    let vk = match keycode {
        // Modifiers (left variants win, like C#).
        0x38 => 0xA0, // kVK_Shift -> VK_LSHIFT
        0x3C => 0xA1, // kVK_RightShift
        0x3B => 0xA2, // kVK_Control
        0x3E => 0xA3, // kVK_RightControl
        0x3A => 0xA4, // kVK_Option -> VK_LMENU
        0x3D => 0xA5, // kVK_RightOption
        0x37 => 0x5B, // kVK_Command -> VK_LWIN
        0x36 => 0x5C, // kVK_RightCommand -> VK_RWIN
        // Misc.
        0x33 => 0x08,
        0x30 => 0x09,
        0x24 => 0x0D,
        0x35 => 0x1B,
        0x31 => 0x20,
        0x74 => 0x21,
        0x79 => 0x22,
        0x77 => 0x23,
        0x73 => 0x24,
        0x7B => 0x25,
        0x7E => 0x26,
        0x7C => 0x27,
        0x7D => 0x28,
        0x75 => 0x2E,
        0x39 => 0x14,
        0x72 => 0x13,
        // Digits.
        0x1D => 0x30,
        0x12 => 0x31,
        0x13 => 0x32,
        0x14 => 0x33,
        0x15 => 0x34,
        0x17 => 0x35,
        0x16 => 0x36,
        0x1A => 0x37,
        0x1C => 0x38,
        0x19 => 0x39,
        // Numpad.
        0x52 => 0x60,
        0x53 => 0x61,
        0x54 => 0x62,
        0x55 => 0x63,
        0x56 => 0x64,
        0x57 => 0x65,
        0x58 => 0x66,
        0x59 => 0x67,
        0x5B => 0x68,
        0x5C => 0x69,
        0x45 => 0x6B, // kVK_ANSI_KeypadPlus -> VK_ADD
        0x43 => 0x6A, // kVK_ANSI_KeypadMultiply -> VK_MULTIPLY
        0x4E => 0x6D, // kVK_ANSI_KeypadMinus -> VK_SUBTRACT
        0x4B => 0x6F, // kVK_ANSI_KeypadDivide -> VK_DIVIDE
        0x41 => 0x6E, // kVK_ANSI_KeypadDecimal -> VK_DECIMAL
        0x47 => 0x0C, // kVK_ANSI_KeypadClear -> VK_CLEAR
        0x4C => 0x0D, // kVK_ANSI_KeypadEnter -> VK_RETURN (no distinct VK)
        // Keypad "=" has no distinct VK; the Linux tables record
        // KP_Equal as VK_OEM_PLUS, so do the same instead of
        // dropping the key from recordings/hotkeys entirely.
        0x51 => 0xBB, // kVK_ANSI_KeypadEqual -> VK_OEM_PLUS
        0x5F => 0x6C, // kVK_JIS_KeypadComma -> VK_SEPARATOR
        0x68 => 0x15, // kVK_JIS_Kana -> VK_KANA
        // Legacy volume keycodes: physical volume keys normally
        // arrive as aux-control events, but a keyboard/driver that
        // delivers them as key events should still record (and
        // match hotkeys) as the volume VKs playback injects.
        0x48 => 0xAF, // kVK_VolumeUp -> VK_VOLUME_UP
        0x49 => 0xAE, // kVK_VolumeDown -> VK_VOLUME_DOWN
        0x4A => 0xAD, // kVK_Mute -> VK_VOLUME_MUTE
        // Letters.
        0x00 => 0x41, // A
        0x01 => 0x53, // S
        0x02 => 0x44, // D
        0x03 => 0x46, // F
        0x04 => 0x48, // H
        0x05 => 0x47, // G
        0x06 => 0x5A, // Z
        0x07 => 0x58, // X
        0x08 => 0x43, // C
        0x09 => 0x56, // V
        0x0B => 0x42, // B
        0x0C => 0x51, // Q
        0x0D => 0x57, // W
        0x0E => 0x45, // E
        0x0F => 0x52, // R
        0x10 => 0x59, // Y
        0x11 => 0x54, // T
        0x20 => 0x55, // U
        0x1F => 0x4F, // O
        0x22 => 0x49, // I
        0x23 => 0x50, // P
        0x25 => 0x4C, // L
        0x26 => 0x4A, // J
        0x28 => 0x4B, // K
        0x2B => 0xBC, // comma
        0x2C => 0xBF, // slash
        0x2D => 0x4E, // N
        0x2E => 0x4D, // M
        0x2F => 0xBE, // period
        0x32 => 0xC0, // grave
        // F-keys.
        0x7A => 0x70, // F1
        0x78 => 0x71, // F2
        0x63 => 0x72, // F3
        0x76 => 0x73, // F4
        0x60 => 0x74, // F5
        0x61 => 0x75, // F6
        0x62 => 0x76, // F7
        0x64 => 0x77, // F8
        0x65 => 0x78, // F9
        0x6D => 0x79, // F10
        0x67 => 0x7A, // F11
        0x6F => 0x7B, // F12
        0x69 => 0x7C, // F13
        0x6B => 0x7D, // F14
        0x71 => 0x7E, // F15
        0x6A => 0x7F, // F16
        0x40 => 0x80, // F17
        0x4F => 0x81, // F18
        0x50 => 0x82, // F19
        0x5A => 0x83, // F20
        // OEM.
        0x18 => 0xBB, // =
        0x1B => 0xBD, // -
        0x1E => 0xDD, // ]
        0x21 => 0xDB, // [
        0x27 => 0xDE, // '
        0x29 => 0xBA, // ;
        0x2A => 0xDC, // backslash
        0x0A => 0xE2, // kVK_ISO_Section -> VK_OEM_102
        _ => return None,
    };
    Some(vk)
}

// --------------------------------------------------------- event tap -----

/// All event types the recorder / `watch_any_input` care about.
/// System-defined events are included for the aux-control buttons
/// (volume/media keys never arrive as keyDown/keyUp); consumers
/// filter to that subtype via [`aux_control_key`].
pub fn all_input_event_types() -> Vec<CGEventType> {
    vec![
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
        sysdefined_event_type(),
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::ScrollWheel,
    ]
}

/// RAII guard for a running `CGEventTap` listener. Dropping stops the
/// runloop and joins the listener thread.
pub struct InputTap {
    runloop: Option<CFRunLoop>,
    handle: Option<JoinHandle<()>>,
}

impl InputTap {
    /// Stop the tap and wait for the listener thread to exit.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(rl) = self.runloop.take() {
            // `MacEventTap.Dispose` calls `CFRunLoopWakeUp` after
            // `CFRunLoopStop`: stop only sets a flag that a run loop
            // sleeping in mach_msg does not observe until the next
            // source/timer — without the wakeup `join()` can hang.
            rl.stop();
            unsafe { CFRunLoopWakeUp(rl.as_concrete_TypeRef()) };
        }
        if let Some(h) = self.handle.take() {
            // `JoinHandle::join` on the tap's own runloop thread
            // deadlocks forever. Reachable when `unregister_hotkeys`/
            // recorder `stop`/watch drop runs inside a tap callback —
            // `MacEventTap.Dispose` never joins, it just disables
            // and lets the thread exit asynchronously. Skip the join in
            // that case; the runloop is already stopped+woken above.
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for InputTap {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// `CGEventFlags` → `HotkeyModifiers` — implementation of
/// `MacKeyMap.FlagsToModifiers` (Shift/Control/Alternate/Command bits;
/// CapsLock's `CGEventFlagAlphaShift` is intentionally not mapped, so
/// CapsLock never participates in hotkey matching, like the specified).
pub fn flags_to_hotkey_modifiers(flags: CGEventFlags) -> HotkeyModifiers {
    let bits = flags.bits();
    let mut m = HotkeyModifiers::NONE;
    if bits & 0x0002_0000 != 0 {
        m |= HotkeyModifiers::SHIFT;
    }
    if bits & 0x0004_0000 != 0 {
        m |= HotkeyModifiers::CONTROL;
    }
    if bits & 0x0008_0000 != 0 {
        m |= HotkeyModifiers::ALT;
    }
    if bits & 0x0010_0000 != 0 {
        m |= HotkeyModifiers::WIN;
    }
    m
}

/// Spawn a `CGEventTap` listener on a dedicated thread with its own
/// `CFRunLoop`. `on_event` returns `false` to stop the tap after the
/// current event (used by `watch_any_input`).
///
/// Requires Accessibility (and on newer macOS, Input Monitoring)
/// permission; returns `Err` when the tap cannot be created — e.g. the
/// process is not trusted, in which case `CGEventTapCreate` returns NULL.
pub fn spawn_event_tap<F>(
    events_of_interest: Vec<CGEventType>,
    on_event: F,
) -> Result<InputTap, String>
where
    F: FnMut(CGEventType, &CGEvent) -> bool + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<CFRunLoop>();
    // CGEventTap callbacks are `Fn`, so the FnMut user callback is
    // serialised behind a mutex (the tap delivers events on one thread).
    let on_event = std::sync::Mutex::new(on_event);
    let callback = move |_: CGEventTapProxy, etype: CGEventType, event: &CGEvent| {
        // `TapDisabledByTimeout`/`ByUserInput` pseudo-events never
        // reach here — `run_event_tap` intercepts them (re-enabling
        // the tap) before the user callback, since they can carry an
        // invalid `CGEventRef` (field getters are an FFI hazard).
        let keep_going = on_event
            .lock()
            .map(|mut f| {
                // `MacEventTap` wraps the handler in try/catch and
                // returns the event — a panic must not unwind across the
                // `extern "C"` tap boundary (that aborts the process).
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(etype, event)))
                    .unwrap_or(true)
            })
            .unwrap_or(true);
        if keep_going {
            CallbackResult::Keep
        } else {
            // Stop our own runloop from inside the tap callback — the
            // callback runs on the runloop thread.
            CFRunLoop::get_current().stop();
            CallbackResult::Keep
        }
    };
    // Setup-timeout cancellation: if `finish_tap_setup` gives up waiting
    // for the runloop handoff, the thread must not enter
    // `CFRunLoop::run_current` unsupervised — `run_event_tap` tears the
    // tap down instead of leaving an orphaned live CGEventTap for the
    // process lifetime.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let handle = std::thread::spawn(move || {
        run_event_tap(
            CGEventTapOptions::ListenOnly,
            events_of_interest,
            callback,
            tx,
            cancel_thread,
        );
    });

    // Wait until the tap thread has installed the tap and published its
    // runloop (or died trying — tx drops -> RecvError/timeout).
    finish_tap_setup(rx, handle, cancel)
}

/// Spawn an ACTIVE `CGEventTap` for global hotkeys. Listens to
/// `keyDown` plus system-defined events: volume/media keys never
/// arrive as keyDown, only as aux-control system-defined events,
/// so a keyDown-only mask made a hotkey bound to one silently
/// never fire. `on_event` receives the event type and returns
/// `true` to SWALLOW the event and `false` to let it pass through
/// (unmatched aux-control presses must pass, or the volume/media
/// action itself would break).
pub fn spawn_hotkey_tap<F>(on_event: F) -> Result<InputTap, String>
where
    F: FnMut(CGEventType, &CGEvent) -> bool + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<CFRunLoop>();
    let on_event = std::sync::Mutex::new(on_event);
    let callback = move |_: CGEventTapProxy, etype: CGEventType, event: &CGEvent| {
        if etype as u32 != CGEventType::KeyDown as u32 && etype as u32 != SYSDEFINED_EVENT_TYPE {
            return CallbackResult::Keep;
        }
        // Same FFI-boundary guard as `spawn_event_tap`: panic -> let the
        // event pass through.
        let swallow = on_event
            .lock()
            .map(|mut f| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(etype, event)))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if swallow {
            CallbackResult::Drop
        } else {
            CallbackResult::Keep
        }
    };
    // Same setup-timeout cancellation as `spawn_event_tap`.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let handle = std::thread::spawn(move || {
        // Active tap (Default, not ListenOnly) so matched hotkeys can be
        // swallowed like the specified `return IntPtr.Zero`.
        run_event_tap(
            CGEventTapOptions::Default,
            vec![CGEventType::KeyDown, sysdefined_event_type()],
            callback,
            tx,
            cancel_thread,
        );
    });

    finish_tap_setup(rx, handle, cancel)
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

/// Tap-thread body shared by `spawn_event_tap`/`spawn_hotkey_tap`:
/// create the tap, add its source to this thread's runloop (common
/// modes, like `CGEventTap::with_enabled` did), enable it, publish the
/// runloop to the guard, and run until stopped. Owning the tap here —
/// instead of `with_enabled`, which hides it — lets the callback
/// re-enable the tap when macOS disables it.
///
/// macOS disables a tap whose callback runs too long
/// (`kCGEventTapDisabledByTimeout`), on certain user-input conditions
/// (`kCGEventTapDisabledByUserInput`), and across system sleep/wake;
/// each disable is reported to the callback as a pseudo-event
/// regardless of the event mask. Without a `CGEventTapEnable(tap,
/// true)` the tap stays dead for the process lifetime — recording /
/// hotkeys silently stop while the UI still shows them armed (the specified
/// reference has the same hole; ENG-10 / internal notes L59+AC28). The
/// pseudo-events can also carry an invalid `CGEventRef`, so they are
/// intercepted here and never reach the user callback (AE15).
fn run_event_tap<F>(
    options: CGEventTapOptions,
    events_of_interest: Vec<CGEventType>,
    callback: F,
    tx: mpsc::Sender<CFRunLoop>,
    cancel: Arc<AtomicBool>,
) where
    F: Fn(CGEventTapProxy, CGEventType, &CGEvent) -> CallbackResult + Send + 'static,
{
    // The tap's mach port, published once the tap exists so the
    // callback can re-enable it. Stored as `usize` (the raw
    // `CFMachPortRef` is not `Send`); only the tap thread reads it —
    // callbacks are delivered on this thread's runloop — and it is
    // cleared below before the tap is dropped, so it never dangles.
    let tap_port = Arc::new(std::sync::Mutex::new(0usize));
    let tap_port_cb = Arc::clone(&tap_port);
    let callback = move |proxy: CGEventTapProxy, etype: CGEventType, event: &CGEvent| {
        if matches!(
            etype,
            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
        ) {
            if let Ok(port) = tap_port_cb.lock() {
                if *port != 0 {
                    // SAFETY: `port` is this tap's live CFMachPortRef
                    // (set before the tap was enabled, cleared before
                    // it is dropped); CGEventTapEnable is the
                    // documented recovery for both disable reasons.
                    unsafe { CGEventTapEnable(*port as CFMachPortRef, true) };
                }
            }
            return CallbackResult::Keep;
        }
        callback(proxy, etype, event)
    };
    let Ok(tap) = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        options,
        events_of_interest,
        callback,
    ) else {
        // Tap creation failed (not trusted) — `tx` drops here and
        // `finish_tap_setup` reports the setup failure.
        return;
    };
    if let Ok(mut port) = tap_port.lock() {
        *port = tap.mach_port().as_concrete_TypeRef() as usize;
    }
    // Same construction `CGEventTap::with_enabled` used internally.
    let loop_source = tap
        .mach_port()
        .create_runloop_source(0)
        .expect("Runloop source creation failed");
    CFRunLoop::get_current().add_source(&loop_source, unsafe { kCFRunLoopCommonModes });
    tap.enable();
    // Hand the runloop to the guard so Drop can stop it even when no
    // input event ever arrives.
    let _ = tx.send(CFRunLoop::get_current());
    if !cancel.load(Ordering::Relaxed) {
        CFRunLoop::run_current();
    }
    // Runloop stopped (or setup cancelled): clear this implementation before the
    // tap drops (Drop invalidates the mach port), so a late callback
    // can never re-enable a dead tap.
    if let Ok(mut port) = tap_port.lock() {
        *port = 0;
    }
    drop(loop_source);
    drop(tap);
}

/// Shared tail of `spawn_event_tap`/`spawn_hotkey_tap`. On setup
/// timeout a merely-SLOW tap thread may still publish its runloop
/// late — grab it, stop+wake it, and join, rather than `join()`-ing
/// blindly into `CFRunLoop::run_current` forever (a permanent UI
/// freeze when called from `try_register_hotkey`/`start_input_tap`).
/// `cancel` is set on every failure path so a thread that has not yet
/// reached `run_current` exits `run_event_tap` instead, tearing the
/// tap down so no orphaned live CGEventTap survives. If the runloop
/// never arrives the thread is
/// stuck before `run_current`; it is detached rather than hang the
/// caller, and the flag still bounds the damage to whatever it was
/// doing inside tap creation.
fn finish_tap_setup(
    rx: mpsc::Receiver<CFRunLoop>,
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
) -> Result<InputTap, String> {
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(runloop) => Ok(InputTap {
            runloop: Some(runloop),
            handle: Some(handle),
        }),
        Err(e) => {
            // Arm cancellation BEFORE draining: a thread that publishes
            // its runloop during the drain below may already have passed
            // the flag check, so the explicit stop+wake+join there stays
            // necessary; a thread that hasn't reached the check exits on
            // its own and `join` returns immediately.
            cancel.store(true, Ordering::Relaxed);
            for _ in 0..10 {
                if let Ok(rl) = rx.recv_timeout(Duration::from_millis(200)) {
                    rl.stop();
                    unsafe { CFRunLoopWakeUp(rl.as_concrete_TypeRef()) };
                    let _ = handle.join();
                    return Err(format!(
                        "CGEventTap setup failed: {e} (Accessibility/Input Monitoring permission?)"
                    ));
                }
            }
            Err(format!(
                "CGEventTap setup failed: {e} (Accessibility/Input Monitoring permission?)"
            ))
        }
    }
}

// ------------------------------------------------------------- tests -----

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_to_keycode_letters() {
        assert_eq!(vk_to_mac_keycode(0x41), Some(0x00)); // A
        assert_eq!(vk_to_mac_keycode(0x5A), Some(0x06)); // Z
        assert_eq!(vk_to_mac_keycode(0x4B), Some(0x28)); // K
    }

    #[test]
    fn vk_to_keycode_modifiers_and_misc() {
        assert_eq!(vk_to_mac_keycode(0xA0), Some(0x38)); // LShift
        assert_eq!(vk_to_mac_keycode(0x10), Some(0x38)); // generic Shift
        assert_eq!(vk_to_mac_keycode(0xA1), Some(0x3C)); // RShift
        assert_eq!(vk_to_mac_keycode(0xA4), Some(0x3A)); // LAlt -> Option
        assert_eq!(vk_to_mac_keycode(0x5B), Some(0x37)); // LWin -> Command
        assert_eq!(vk_to_mac_keycode(0x0D), Some(0x24)); // Enter
        assert_eq!(vk_to_mac_keycode(0x1B), Some(0x35)); // Esc
        assert_eq!(vk_to_mac_keycode(0x08), Some(0x33)); // Backspace
        assert_eq!(vk_to_mac_keycode(0x0C), Some(0x47)); // Clear -> kVK_ANSI_KeypadClear
    }

    #[test]
    fn vk_to_keycode_digits_fkeys_oem_numpad() {
        assert_eq!(vk_to_mac_keycode(0x30), Some(0x1D)); // '0'
        assert_eq!(vk_to_mac_keycode(0x39), Some(0x19)); // '9'
        assert_eq!(vk_to_mac_keycode(0x70), Some(0x7A)); // F1
        assert_eq!(vk_to_mac_keycode(0x83), Some(0x5A)); // F20 -> kVK_F20
        assert_eq!(vk_to_mac_keycode(0x7F), Some(0x6A)); // F16
        assert_eq!(vk_to_mac_keycode(0x84), None); // F21+ unmapped (behaviour compatibility)
        assert_eq!(vk_to_mac_keycode(0xBA), Some(0x29)); // ;
        assert_eq!(vk_to_mac_keycode(0xC0), Some(0x32)); // `
        assert_eq!(vk_to_mac_keycode(0x60), Some(0x52)); // NumPad0
        assert_eq!(vk_to_mac_keycode(0x6F), Some(0x4B)); // NumPadDivide -> kVK_ANSI_KeypadDivide
        assert_eq!(vk_to_mac_keycode(0x00), None);
        assert_eq!(vk_to_mac_keycode(999), None);
    }

    #[test]
    fn keycode_to_vk_roundtrip_canonical() {
        // Vks that are the first-wins winners of the reverse map round-trip
        // exactly; collapsed aliases (0x10->0x38->0xA0) intentionally don't.
        for vk in [
            0x41, 0x5A, 0x30, 0x39, 0x0D, 0x1B, 0x08, 0x20, 0x21, 0x70, 0x7F, 0x60, 0x6F, 0xBA,
            0xC0,
        ] {
            let kc = vk_to_mac_keycode(vk).expect("vk should map");
            assert_eq!(mac_keycode_to_vk(kc), Some(vk), "vk {vk:#x}");
        }
        // Collapsed aliases map to the left-generic VK.
        assert_eq!(
            vk_to_mac_keycode(0x10).and_then(mac_keycode_to_vk),
            Some(0xA0)
        );
        // VK_RWIN is NOT collapsed anymore: it round-trips to itself via
        // kVK_RightCommand (0x36).
        assert_eq!(
            vk_to_mac_keycode(0x5C).and_then(mac_keycode_to_vk),
            Some(0x5C)
        );
    }

    #[test]
    fn keycode_to_vk_known_values() {
        assert_eq!(mac_keycode_to_vk(0x00), Some(0x41)); // A
        assert_eq!(mac_keycode_to_vk(0x38), Some(0xA0)); // Shift -> LShift
        assert_eq!(mac_keycode_to_vk(0x37), Some(0x5B)); // Command -> LWin
        assert_eq!(mac_keycode_to_vk(0x3A), Some(0xA4)); // Option -> LAlt
        assert_eq!(mac_keycode_to_vk(0x24), Some(0x0D)); // Return
        assert_eq!(mac_keycode_to_vk(0x7A), Some(0x70)); // F1
        assert_eq!(mac_keycode_to_vk(0xFFFF), None);
    }

    #[test]
    fn keycode_numpad_and_f18_f20_values() {
        // Numpad operators map to the real kVK_ANSI_Keypad* codes.
        assert_eq!(vk_to_mac_keycode(0x6A), Some(0x43)); // Multiply
        assert_eq!(vk_to_mac_keycode(0x6B), Some(0x45)); // Add
        assert_eq!(vk_to_mac_keycode(0x6D), Some(0x4E)); // Subtract
        assert_eq!(vk_to_mac_keycode(0x6E), Some(0x41)); // Decimal
        assert_eq!(vk_to_mac_keycode(0x6F), Some(0x4B)); // Divide
        assert_eq!(vk_to_mac_keycode(0x6C), Some(0x5F)); // Separator -> JIS KeypadComma
                                                         // F17..F20.
        assert_eq!(vk_to_mac_keycode(0x80), Some(0x40)); // F17
        assert_eq!(vk_to_mac_keycode(0x81), Some(0x4F)); // F18
        assert_eq!(vk_to_mac_keycode(0x82), Some(0x50)); // F19
        assert_eq!(vk_to_mac_keycode(0x83), Some(0x5A)); // F20
                                                         // Right Command.
        assert_eq!(vk_to_mac_keycode(0x5C), Some(0x36)); // RWin -> kVK_RightCommand
                                                         // Reverse direction.
        assert_eq!(mac_keycode_to_vk(0x43), Some(0x6A)); // KeypadMultiply
        assert_eq!(mac_keycode_to_vk(0x4E), Some(0x6D)); // KeypadMinus
        assert_eq!(mac_keycode_to_vk(0x4B), Some(0x6F)); // KeypadDivide
        assert_eq!(mac_keycode_to_vk(0x41), Some(0x6E)); // KeypadDecimal
        assert_eq!(mac_keycode_to_vk(0x4C), Some(0x0D)); // KeypadEnter -> Return
        assert_eq!(mac_keycode_to_vk(0x4F), Some(0x81)); // F18
        assert_eq!(mac_keycode_to_vk(0x50), Some(0x82)); // F19
        assert_eq!(mac_keycode_to_vk(0x5A), Some(0x83)); // F20
        assert_eq!(mac_keycode_to_vk(0x36), Some(0x5C)); // RightCommand -> RWin
                                                         // 0x5D is kVK_JIS_Yen — no VK equivalent, stays unmapped.
        assert_eq!(mac_keycode_to_vk(0x5D), None);
    }

    #[test]
    fn insert_numlock_oem102_and_media_keys() {
        // Insert/NumLock inject the physical key at their position
        // on a Mac extended keyboard; recording keeps the older
        // canonical identities (Pause/Clear) for those keycodes.
        assert_eq!(vk_to_mac_keycode(0x2D), Some(0x72)); // Insert -> Help position
        assert_eq!(vk_to_mac_keycode(0x90), Some(0x47)); // NumLock -> KeypadClear
        assert_eq!(mac_keycode_to_vk(0x72), Some(0x13)); // Help records as Pause
        assert_eq!(mac_keycode_to_vk(0x47), Some(0x0C)); // KeypadClear records as Clear
                                                         // Extra ISO key round-trips.
        assert_eq!(vk_to_mac_keycode(0xE2), Some(0x0A)); // OEM_102 -> ISO Section
        assert_eq!(mac_keycode_to_vk(0x0A), Some(0xE2));
        // Apps/Menu has no Mac equivalent: pinned unmapped.
        assert_eq!(vk_to_mac_keycode(0x5D), None);
        // Media/volume VKs are aux-control events, not keycodes.
        assert_eq!(vk_to_nx_keytype(0xAD), Some(7)); // mute
        assert_eq!(vk_to_nx_keytype(0xAE), Some(1)); // volume down
        assert_eq!(vk_to_nx_keytype(0xAF), Some(0)); // volume up
        assert_eq!(vk_to_nx_keytype(0xB0), Some(17)); // next track
        assert_eq!(vk_to_nx_keytype(0xB1), Some(18)); // previous track
        assert_eq!(vk_to_nx_keytype(0xB3), Some(16)); // play/pause
        assert_eq!(vk_to_nx_keytype(0xB2), None); // stop: no NX equivalent
        assert_eq!(vk_to_nx_keytype(0x41), None); // 'A' is a keycode, not media
    }

    #[test]
    fn help_separator_kana_and_keypad_equal_keys() {
        // Playback: these VKs have a real physical macOS key and
        // must not be silently dropped.
        assert_eq!(vk_to_mac_keycode(0x2F), Some(0x72)); // Help -> kVK_Help
        assert_eq!(vk_to_mac_keycode(0x6C), Some(0x5F)); // Separator -> JIS KeypadComma
        assert_eq!(vk_to_mac_keycode(0x15), Some(0x68)); // Kana -> JIS Kana
                                                         // Recording/hotkey reverse direction round-trips Separator
                                                         // and Kana; the Help key keeps Pause as its canonical
                                                         // recording identity (Insert/Pause/Help share the key).
        assert_eq!(mac_keycode_to_vk(0x5F), Some(0x6C));
        assert_eq!(mac_keycode_to_vk(0x68), Some(0x15));
        assert_eq!(mac_keycode_to_vk(0x72), Some(0x13));
        // Keypad "=" records as OEM_PLUS (Linux KP_Equal parity);
        // legacy volume keycodes record as the volume VKs.
        assert_eq!(mac_keycode_to_vk(0x51), Some(0xBB));
        assert_eq!(mac_keycode_to_vk(0x48), Some(0xAF));
        assert_eq!(mac_keycode_to_vk(0x49), Some(0xAE));
        assert_eq!(mac_keycode_to_vk(0x4A), Some(0xAD));
    }
}
