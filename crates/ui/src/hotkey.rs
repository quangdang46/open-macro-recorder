//! Rust-side helpers for the `HotkeyControl` Slint component.
//!
//! These mirror the logic inside `hotkey_control.slint` for consumers that
//! only deal with the `(vk_code, modifiers)` pair outside of the UI, e.g.
//! serialising a hotkey or comparing chords. The component itself keeps its
//! state in the `vk-code` / `modifier-flags` properties.

/// `HotkeyModifiers.Alt` from the engine (`MacroRecorder.Hotkey.HotkeyModifiers`).
pub const MOD_ALT: i32 = 1;
/// `HotkeyModifiers.Control`.
pub const MOD_CTRL: i32 = 2;
/// `HotkeyModifiers.Shift`.
pub const MOD_SHIFT: i32 = 4;
/// `HotkeyModifiers.Win` (recorder variant only).
pub const MOD_WIN: i32 = 8;

/// Windows virtual-key codes used by the component (subset of `winapi`/`windows`
/// VK constants, kept as plain `i32` so the engine does not need a Win32 dep).
pub mod vk {
    pub const BACK: i32 = 0x08;
    pub const TAB: i32 = 0x09;
    pub const RETURN: i32 = 0x0D;
    pub const SHIFT: i32 = 0x10;
    pub const CONTROL: i32 = 0x11;
    pub const MENU: i32 = 0x12;
    pub const PAUSE: i32 = 0x13;
    pub const CAPITAL: i32 = 0x14;
    pub const ESCAPE: i32 = 0x1B;
    pub const SPACE: i32 = 0x20;
    pub const PRIOR: i32 = 0x21; // PageUp
    pub const NEXT: i32 = 0x22; // PageDown
    pub const END: i32 = 0x23;
    pub const HOME: i32 = 0x24;
    pub const LEFT: i32 = 0x25;
    pub const UP: i32 = 0x26;
    pub const RIGHT: i32 = 0x27;
    pub const DOWN: i32 = 0x28;
    pub const SELECT: i32 = 0x29;
    pub const PRINT: i32 = 0x2A;
    pub const EXECUTE: i32 = 0x2B;
    pub const SNAPSHOT: i32 = 0x2C; // PrintScreen
    pub const INSERT: i32 = 0x2D;
    pub const DELETE: i32 = 0x2E;
    pub const HELP: i32 = 0x2F;
    pub const LWIN: i32 = 0x5B;
    pub const RWIN: i32 = 0x5C;
    pub const APPS: i32 = 0x5D;
    pub const NUMPAD0: i32 = 0x60;
    pub const F1: i32 = 0x70;
    pub const OEM_1: i32 = 0xBA; // ;:
    pub const OEM_PLUS: i32 = 0xBB; // =+
    pub const OEM_COMMA: i32 = 0xBC; // ,<
    pub const OEM_MINUS: i32 = 0xBD; // -_
    pub const OEM_PERIOD: i32 = 0xBE; // .>
    pub const OEM_2: i32 = 0xBF; // /?
    pub const OEM_3: i32 = 0xC0; // `~
    pub const OEM_4: i32 = 0xDB; // [{
    pub const OEM_5: i32 = 0xDC; // \|
    pub const OEM_6: i32 = 0xDD; // ]}
    pub const OEM_7: i32 = 0xDE; // '"
    pub const ATTN: i32 = 0xF6;
    pub const CRSEL: i32 = 0xF7;
    pub const EXSEL: i32 = 0xF8;
    pub const EREOF: i32 = 0xF9;
    pub const PLAY: i32 = 0xFA;
    pub const ZOOM: i32 = 0xFB;
    pub const NONAME: i32 = 0xFC;
    pub const PA1: i32 = 0xFD;
    pub const OEM_CLEAR: i32 = 0xFE;
}

/// `true` when the chord carries no key (vk_code == 0), matching
/// `Hotkey.Empty` in the specified code (`(int)KeyCode == 0`).
pub fn is_empty(vk_code: i32) -> bool {
    vk_code == 0
}

/// `System.Windows.Forms.Keys.ToString()` for a VK-sized value — the
/// exact text `HotkeyControl.Redraw` renders for `_hotkey`
/// (the specification,
/// identical in the MacroLauncher tree). `Keys` is a flags enum, so
/// values that decompose into named members render comma-joined
/// (e.g. `7` -> `"LButton, XButton2"`); undefined values render as
/// decimal (`64` -> `"64"`).
///
/// Table verified verbatim against .NET Framework 4.x `Enum.ToString`
/// via csc.exe under the Wine reference (docs/internal design notes §16) — the same
/// output `hotkey_control.slint::keys-name` reproduces for the capture
/// field. There is deliberately NO `Substring(1)` strip here: that
/// quirk belongs only to `Hotkey.GetStringRepresentation` (vk 48-57,
/// IL-verified) used by read-only displays — implemented in
/// `engine::primitives::keys_representation`. An earlier version of
/// this function copied the removed cross-platform design `HotkeyBindings.KeyName`
/// approximation (`vk <= 0x39` drops the first char, `"0x{vk:X2}"`
/// fallback); the reference shows the real control never strips.
pub fn key_name(vk_code: i32) -> String {
    let name = match vk_code {
        0 => "None",
        1 => "LButton",
        2 => "RButton",
        3 => "Cancel",
        4 => "MButton",
        5 => "XButton1",
        6 => "XButton2",
        7 => "LButton, XButton2",
        8 => "Back",
        9 => "Tab",
        10 => "LineFeed",
        11 => "LButton, LineFeed",
        12 => "Clear",
        13 => "Return",
        14 => "RButton, Clear",
        15 => "RButton, Return",
        16 => "ShiftKey",
        17 => "ControlKey",
        18 => "Menu",
        19 => "Pause",
        20 => "Capital",
        21 => "KanaMode",
        22 => "RButton, Capital",
        23 => "JunjaMode",
        24 => "FinalMode",
        25 => "HanjaMode",
        26 => "RButton, FinalMode",
        27 => "Escape",
        28 => "IMEConvert",
        29 => "IMENonconvert",
        30 => "IMEAceept",
        31 => "IMEModeChange",
        32 => "Space",
        33 => "PageUp",
        34 => "Next",
        35 => "End",
        36 => "Home",
        37 => "Left",
        38 => "Up",
        39 => "Right",
        40 => "Down",
        41 => "Select",
        42 => "Print",
        43 => "Execute",
        44 => "PrintScreen",
        45 => "Insert",
        46 => "Delete",
        47 => "Help",
        48 => "D0",
        49 => "D1",
        50 => "D2",
        51 => "D3",
        52 => "D4",
        53 => "D5",
        54 => "D6",
        55 => "D7",
        56 => "D8",
        57 => "D9",
        58 => "RButton, D8",
        59 => "RButton, D9",
        60 => "MButton, D8",
        61 => "MButton, D9",
        62 => "XButton2, D8",
        63 => "XButton2, D9",
        64 => "64",
        65 => "A",
        66 => "B",
        67 => "C",
        68 => "D",
        69 => "E",
        70 => "F",
        71 => "G",
        72 => "H",
        73 => "I",
        74 => "J",
        75 => "K",
        76 => "L",
        77 => "M",
        78 => "N",
        79 => "O",
        80 => "P",
        81 => "Q",
        82 => "R",
        83 => "S",
        84 => "T",
        85 => "U",
        86 => "V",
        87 => "W",
        88 => "X",
        89 => "Y",
        90 => "Z",
        91 => "LWin",
        92 => "RWin",
        93 => "Apps",
        94 => "RButton, RWin",
        95 => "Sleep",
        96 => "NumPad0",
        97 => "NumPad1",
        98 => "NumPad2",
        99 => "NumPad3",
        100 => "NumPad4",
        101 => "NumPad5",
        102 => "NumPad6",
        103 => "NumPad7",
        104 => "NumPad8",
        105 => "NumPad9",
        106 => "Multiply",
        107 => "Add",
        108 => "Separator",
        109 => "Subtract",
        110 => "Decimal",
        111 => "Divide",
        112 => "F1",
        113 => "F2",
        114 => "F3",
        115 => "F4",
        116 => "F5",
        117 => "F6",
        118 => "F7",
        119 => "F8",
        120 => "F9",
        121 => "F10",
        122 => "F11",
        123 => "F12",
        124 => "F13",
        125 => "F14",
        126 => "F15",
        127 => "F16",
        128 => "F17",
        129 => "F18",
        130 => "F19",
        131 => "F20",
        132 => "F21",
        133 => "F22",
        134 => "F23",
        135 => "F24",
        136 => "Back, F17",
        137 => "Back, F18",
        138 => "Back, F19",
        139 => "Back, F20",
        140 => "Back, F21",
        141 => "Back, F22",
        142 => "Back, F23",
        143 => "Back, F24",
        144 => "NumLock",
        145 => "Scroll",
        146 => "RButton, NumLock",
        147 => "RButton, Scroll",
        148 => "MButton, NumLock",
        149 => "MButton, Scroll",
        150 => "XButton2, NumLock",
        151 => "XButton2, Scroll",
        152 => "Back, NumLock",
        153 => "Back, Scroll",
        154 => "LineFeed, NumLock",
        155 => "LineFeed, Scroll",
        156 => "Clear, NumLock",
        157 => "Clear, Scroll",
        158 => "RButton, Clear, NumLock",
        159 => "RButton, Clear, Scroll",
        160 => "LShiftKey",
        161 => "RShiftKey",
        162 => "LControlKey",
        163 => "RControlKey",
        164 => "LMenu",
        165 => "RMenu",
        166 => "BrowserBack",
        167 => "BrowserForward",
        168 => "BrowserRefresh",
        169 => "BrowserStop",
        170 => "BrowserSearch",
        171 => "BrowserFavorites",
        172 => "BrowserHome",
        173 => "VolumeMute",
        174 => "VolumeDown",
        175 => "VolumeUp",
        176 => "MediaNextTrack",
        177 => "MediaPreviousTrack",
        178 => "MediaStop",
        179 => "MediaPlayPause",
        180 => "LaunchMail",
        181 => "SelectMedia",
        182 => "LaunchApplication1",
        183 => "LaunchApplication2",
        184 => "Back, MediaNextTrack",
        185 => "Back, MediaPreviousTrack",
        186 => "Oem1",
        187 => "Oemplus",
        188 => "Oemcomma",
        189 => "OemMinus",
        190 => "OemPeriod",
        191 => "OemQuestion",
        192 => "Oemtilde",
        193 => "LButton, Oemtilde",
        194 => "RButton, Oemtilde",
        195 => "Cancel, Oemtilde",
        196 => "MButton, Oemtilde",
        197 => "XButton1, Oemtilde",
        198 => "XButton2, Oemtilde",
        199 => "LButton, XButton2, Oemtilde",
        200 => "Back, Oemtilde",
        201 => "Tab, Oemtilde",
        202 => "LineFeed, Oemtilde",
        203 => "LButton, LineFeed, Oemtilde",
        204 => "Clear, Oemtilde",
        205 => "Return, Oemtilde",
        206 => "RButton, Clear, Oemtilde",
        207 => "RButton, Return, Oemtilde",
        208 => "ShiftKey, Oemtilde",
        209 => "ControlKey, Oemtilde",
        210 => "Menu, Oemtilde",
        211 => "Pause, Oemtilde",
        212 => "Capital, Oemtilde",
        213 => "KanaMode, Oemtilde",
        214 => "RButton, Capital, Oemtilde",
        215 => "JunjaMode, Oemtilde",
        216 => "FinalMode, Oemtilde",
        217 => "HanjaMode, Oemtilde",
        218 => "RButton, FinalMode, Oemtilde",
        219 => "OemOpenBrackets",
        220 => "Oem5",
        221 => "Oem6",
        222 => "Oem7",
        223 => "Oem8",
        224 => "Space, Oemtilde",
        225 => "PageUp, Oemtilde",
        226 => "OemBackslash",
        227 => "LButton, OemBackslash",
        228 => "Home, Oemtilde",
        229 => "ProcessKey",
        230 => "MButton, OemBackslash",
        231 => "Packet",
        232 => "Down, Oemtilde",
        233 => "Select, Oemtilde",
        234 => "Back, OemBackslash",
        235 => "Tab, OemBackslash",
        236 => "PrintScreen, Oemtilde",
        237 => "Back, ProcessKey",
        238 => "Clear, OemBackslash",
        239 => "Back, Packet",
        240 => "D0, Oemtilde",
        241 => "D1, Oemtilde",
        242 => "ShiftKey, OemBackslash",
        243 => "ControlKey, OemBackslash",
        244 => "D4, Oemtilde",
        245 => "ShiftKey, ProcessKey",
        246 => "Attn",
        247 => "Crsel",
        248 => "Exsel",
        249 => "EraseEof",
        250 => "Play",
        251 => "Zoom",
        252 => "NoName",
        253 => "Pa1",
        254 => "OemClear",
        255 => "LButton, OemClear",
        _ => return keys_flags_fallback(vk_code),
    };
    name.to_string()
}

/// `Enum.ToString` fallback for `Keys` values outside the probed
/// 0..=255 VK range. The only `Keys` members above 255 are the modifier
/// flags Shift=0x10000, Control=0x20000, Alt=0x40000; they decompose
/// greedily and emit in ascending-value order ("LButton, Shift"), with
/// any unrepresentable remainder appended as decimal — unreachable for
/// real VK captures (all <= 0xFE) but kept for corrupt/foreign values.
fn keys_flags_fallback(vk_code: i32) -> String {
    if vk_code < 0 {
        return vk_code.to_string();
    }
    let mut rem = vk_code;
    let mut high: Vec<&'static str> = Vec::new();
    for (flag, name) in [(0x10000, "Shift"), (0x20000, "Control"), (0x40000, "Alt")] {
        if rem & flag == flag {
            high.push(name);
            rem &= !flag;
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if rem != 0 {
        // The low part sorts before every modifier flag; a value in
        // 1..=255 recurses into the literal table (possibly yielding an
        // already-composite name), anything else is decimal like
        // `Enum.ToString`'s numeric fallback.
        parts.push(if (1..=255).contains(&rem) {
            key_name(rem)
        } else {
            rem.to_string()
        });
    }
    parts.extend(high.iter().map(|s| (*s).to_string()));
    parts.join(", ")
}

/// Engine `HotkeyModifiers` flags (Alt=1 Ctrl=2 Shift=4 Win=8) -> the
/// `System.Windows.Forms.Keys` value `HotkeyControl` keeps in
/// `_modifiers`: Keys.Shift=0x10000, Keys.Control=0x20000,
/// Keys.Alt=0x40000.
/// Win has no `Keys.Modifiers` bit, so MOD_WIN contributes nothing
/// here; display helpers append it separately.
pub fn modifiers_to_keys(modifier: i32) -> i32 {
    let mut v = 0;
    if modifier & MOD_SHIFT != 0 {
        v |= 0x10000;
    }
    if modifier & MOD_CTRL != 0 {
        v |= 0x20000;
    }
    if modifier & MOD_ALT != 0 {
        v |= 0x40000;
    }
    v
}

/// Modifier names joined `", "` in Shift/Control/Alt/Win order,
/// yielding `"Shift, Control, Alt, Win"` for the full set and
/// `"None"` when empty. Win is shown like every other modifier:
/// every backend arms it, so dropping it here would label a stored
/// Win chord as the plain chord.
pub fn modifiers_display(modifier: i32) -> String {
    let v = modifiers_to_keys(modifier);
    let mut parts = Vec::new();
    if v & 0x10000 != 0 {
        parts.push("Shift");
    }
    if v & 0x20000 != 0 {
        parts.push("Control");
    }
    if v & 0x40000 != 0 {
        parts.push("Alt");
    }
    if modifier & MOD_WIN != 0 {
        parts.push("Win");
    }
    if parts.is_empty() {
        return "None".to_string();
    }
    parts.join(", ")
}

/// `HotkeyControl.Redraw` display text for a programmatically loaded
/// chord — `Redraw(bCalledProgramatically: true)`
///:
///   * `_hotkey == 0 || 91 || 92` -> `"None"`
///   * no modifiers -> `_hotkey.ToString()`
///   * else -> `_modifiers.ToString() + " + " + _hotkey.ToString()`,
///     after zeroing `_hotkey` 16/17/18 (ShiftKey/ControlKey/Menu),
///     which makes the key part render `"None"`.
/// The capture-time `"Invalid key"` / default-modifier arms only run
/// when `bCalledProgramatically` is false, so they cannot arise for a
/// stored binding — an unbound row is just `"None"`.
pub fn redraw_text(vk_code: i32, modifier: i32) -> String {
    if vk_code == 0 || vk_code == 91 || vk_code == 92 {
        return "None".to_string();
    }
    if modifiers_to_keys(modifier) == 0 && modifier & MOD_WIN == 0 {
        return key_name(vk_code);
    }
    let key = if vk_code == 16 || vk_code == 17 || vk_code == 18 {
        0
    } else {
        vk_code
    };
    format!("{} + {}", modifiers_display(modifier), key_name(key))
}

/// `event.text` for special keys carries the key CHAR, not the `Key`
/// variant name: editing keys arrive as control codes, the rest as PUA
/// chars (i-slint-common `key_codes.rs`). Maps those chars to VK;
/// `None` for printable/unknown chars (handled by the ASCII table).
fn slint_key_char_vk(c: char) -> Option<i32> {
    let vk = match c {
        '\u{0008}' => 8,                              // Backspace
        '\u{0009}' | '\u{0019}' => 9,                 // Tab / Backtab
        '\u{000a}' => 13,                             // Return
        '\u{001b}' => 27,                             // Escape
        '\u{007f}' => 46,                             // Delete
        '\u{0010}' | '\u{0015}' => 16,                // Shift / ShiftR -> ShiftKey
        '\u{0011}' | '\u{0016}' => 17,                // Control / ControlR -> ControlKey
        '\u{0012}' => 18,                             // Alt -> Menu
        '\u{0013}' => 165,                            // AltGr -> RMenu
        '\u{0014}' => 20,                             // CapsLock
        '\u{0017}' => 91,                             // Meta -> LWin
        '\u{0018}' => 92,                             // MetaR -> RWin
        '\u{0020}' => 32,                             // Space
        '\u{f700}' => 38,                             // UpArrow
        '\u{f701}' => 40,                             // DownArrow
        '\u{f702}' => 37,                             // LeftArrow
        '\u{f703}' => 39,                             // RightArrow
        '\u{f704}'..='\u{f71b}' => c as i32 - 0xF694, // F1..F24 -> 112..135
        '\u{f727}' => 45,                             // Insert
        '\u{f729}' => 36,                             // Home
        '\u{f72b}' => 35,                             // End
        '\u{f72c}' => 33,                             // PageUp
        '\u{f72d}' => 34,                             // PageDown
        '\u{f72f}' => 145,                            // ScrollLock
        '\u{f730}' => 19,                             // Pause
        '\u{f731}' => 44,                             // SysReq / PrintScreen
        '\u{f734}' => 169,                            // Stop -> BrowserStop (XF86Stop)
        '\u{f735}' => 93,                             // Menu / Apps
        '\u{f748}' => 166,                            // BrowserBack
        _ => return None,
    };
    Some(vk)
}

/// `event.text` (a Slint `Key` name or printable char) -> Windows VK.
/// Mirrors `vk-for-text` in `hotkey_control.slint` — the two must stay in
/// sync; -1 means unmapped (IME, media keys, ...).
pub fn vk_for_text(t: &str) -> i32 {
    let vk = match t {
        "Backspace" => 8,
        "Tab" | "Backtab" => 9,
        "Return" => 13,
        "Escape" => 27,
        "Delete" => 46,
        // the desktop UI `KeyEventArgs.KeyCode` reports the GENERIC
        // ShiftKey/ControlKey/Menu (16/17/18) for BOTH left and right
        // physical modifier presses — verified under the reference's .NET
        // Framework 4.x (VK_LSHIFT and VK_RSHIFT both give KeyCode 16).
        // AltGr keeps VK_RMENU 165 for the `needNonAltGrModifier` lists.
        "Shift" | "ShiftR" => 16,     // -> Keys.ShiftKey
        "Control" | "ControlR" => 17, // -> Keys.ControlKey
        "Alt" => 18,                  // VK_MENU -> Keys.Menu
        "AltGr" => 165,               // VK_RMENU -> Keys.RMenu
        "CapsLock" => 20,
        "Meta" => 91,  // VK_LWIN
        "MetaR" => 92, // VK_RWIN
        "Space" => 32,
        "UpArrow" => 38,
        "DownArrow" => 40,
        "LeftArrow" => 37,
        "RightArrow" => 39,
        "F1" => 112,
        "F2" => 113,
        "F3" => 114,
        "F4" => 115,
        "F5" => 116,
        "F6" => 117,
        "F7" => 118,
        "F8" => 119,
        "F9" => 120,
        "F10" => 121,
        "F11" => 122,
        "F12" => 123,
        "F13" => 124,
        "F14" => 125,
        "F15" => 126,
        "F16" => 127,
        "F17" => 128,
        "F18" => 129,
        "F19" => 130,
        "F20" => 131,
        "F21" => 132,
        "F22" => 133,
        "F23" => 134,
        "F24" => 135,
        "Insert" => 45,
        "Home" => 36,
        "End" => 35,
        "PageUp" => 33,
        "PageDown" => 34,
        "ScrollLock" => 145,
        "Pause" => 19,
        "SysReq" => 44, // PrintScreen
        // BrowserStop, not MediaStop (178): Slint's Stop key is the
        // XF86Stop "stop current operation" keysym, which the Linux
        // backend likewise maps to VK 0xA9; XF86AudioStop is separate.
        "Stop" => 169,
        "Menu" => 93, // Apps / ContextMenu
        "Back" => 166,  // BrowserBack
        _ => {
            // Production `event.text` delivers the key CHAR for special
            // keys (control codes / PUA), not the `Key` variant name
            // matched above — without this every non-printable chord
            // (F-keys, arrows, Tab, Enter, ...) returns -1.
            let mut it = t.chars();
            if let (Some(c), None) = (it.next(), it.next()) {
                if let Some(vk) = slint_key_char_vk(c) {
                    return vk;
                }
            }
            // Printable keys -> VK (US layout, shifted variants too).
            let b = t.as_bytes();
            if b.len() == 1 {
                let c = b[0];
                match c {
                    b'a' | b'A' => 65,
                    b'b' | b'B' => 66,
                    b'c' | b'C' => 67,
                    b'd' | b'D' => 68,
                    b'e' | b'E' => 69,
                    b'f' | b'F' => 70,
                    b'g' | b'G' => 71,
                    b'h' | b'H' => 72,
                    b'i' | b'I' => 73,
                    b'j' | b'J' => 74,
                    b'k' | b'K' => 75,
                    b'l' | b'L' => 76,
                    b'm' | b'M' => 77,
                    b'n' | b'N' => 78,
                    b'o' | b'O' => 79,
                    b'p' | b'P' => 80,
                    b'q' | b'Q' => 81,
                    b'r' | b'R' => 82,
                    b's' | b'S' => 83,
                    b't' | b'T' => 84,
                    b'u' | b'U' => 85,
                    b'v' | b'V' => 86,
                    b'w' | b'W' => 87,
                    b'x' | b'X' => 88,
                    b'y' | b'Y' => 89,
                    b'z' | b'Z' => 90,
                    b'0' | b')' => 48,
                    b'1' | b'!' => 49,
                    b'2' | b'@' => 50,
                    b'3' | b'#' => 51,
                    b'4' | b'$' => 52,
                    b'5' | b'%' => 53,
                    b'6' | b'^' => 54,
                    b'7' | b'&' => 55,
                    b'8' | b'*' => 56,
                    b'9' | b'(' => 57,
                    b'`' | b'~' => 192,
                    b'-' | b'_' => 189,
                    b'=' | b'+' => 187,
                    b'[' | b'{' => 219,
                    b']' | b'}' => 221,
                    b'\\' | b'|' => 220,
                    b';' | b':' => 186,
                    b'\'' | b'"' => 222,
                    b',' | b'<' => 188,
                    b'.' | b'>' => 190,
                    b'/' | b'?' => 191,
                    _ => -1,
                }
            } else {
                -1
            }
        }
    };
    vk
}

/// Menu `ShortcutKeys` label: "" when the hotkey is empty (C# leaves
/// `ShortcutKeys = Keys.None`, which renders no shortcut text).
///
/// The reference assigns `Hotkey.GetKeyWithModifiers()` to
/// `ToolStripMenuItem.ShortcutKeys`, whose text is rendered through
/// `System.Windows.Forms.KeysConverter` — NOT `Hotkey.GetStringRepresentation`
/// (that format is only for the hotkey editor). Verified against the real
/// .NET Framework 4.x `KeysConverter` in the Wine reference prefix: modifiers
/// emit in display-table order Ctrl, Alt, Shift; key names come from the
/// converter's table with `Enum.GetName` fallback. Win is named as a
/// modifier like the others ("Win+X") — every backend arms it, so the
/// label must not collapse it into the key term.
pub fn menu_label(vk_code: i32, modifiers: i32) -> String {
    if is_empty(vk_code) {
        return String::new();
    }
    let mut key: i32 = vk_code & 0xFFFF;
    if modifiers & MOD_SHIFT != 0 {
        key |= 0x0001_0000; // Keys.Shift
    }
    if modifiers & MOD_CTRL != 0 {
        key |= 0x0002_0000; // Keys.Control
    }
    if modifiers & MOD_ALT != 0 {
        key |= 0x0004_0000; // Keys.Alt
    }

    let mut out = String::new();
    for (flag, name) in [
        (0x0002_0000, "Ctrl"),
        (0x0004_0000, "Alt"),
        (0x0001_0000, "Shift"),
    ] {
        if key & flag != 0 {
            out.push_str(name);
            out.push('+');
        }
    }
    if modifiers & MOD_WIN != 0 {
        out.push_str("Win+");
    }
    push_keys_converter_name(&mut out, key & 0xFFFF);
    out
}

/// `KeysConverter.ConvertToString` key-term lookup for the low 16 bits of a
/// `Keys` value, probed verbatim from .NET Framework 4.x (`Framework64
/// v4.0.30319\System.Windows.Forms.dll` in the reference Wine prefix).
/// VKs with no `Keys` member append nothing (leaving e.g. a trailing "Ctrl+").
fn push_keys_converter_name(out: &mut String, key_only: i32) {
    let name = match key_only {
        0x01 => "LButton",
        0x02 => "RButton",
        0x03 => "Cancel",
        0x04 => "MButton",
        0x05 => "XButton1",
        0x06 => "XButton2",
        0x08 => "Back",
        0x09 => "Tab",
        0x0A => "LineFeed",
        0x0C => "Clear",
        0x0D => "Enter",
        0x10 => "ShiftKey",
        0x11 => "ControlKey",
        0x12 => "Menu",
        0x13 => "Pause",
        0x14 => "Capital",
        0x15 => "KanaMode",
        0x17 => "JunjaMode",
        0x18 => "FinalMode",
        0x19 => "HanjaMode",
        0x1B => "Escape",
        0x1C => "IMEConvert",
        0x1D => "IMENonconvert",
        0x1E => "IMEAceept",
        0x1F => "IMEModeChange",
        0x20 => "Space",
        0x21 => "PgUp",
        0x22 => "PgDn",
        0x23 => "End",
        0x24 => "Home",
        0x25 => "Left",
        0x26 => "Up",
        0x27 => "Right",
        0x28 => "Down",
        0x29 => "Select",
        0x2A => "Print",
        0x2B => "Execute",
        0x2C => "PrintScreen",
        0x2D => "Ins",
        0x2E => "Del",
        0x2F => "Help",
        0x30..=0x39 => {
            out.push((b'0' + (key_only - 0x30) as u8) as char);
            return;
        }
        0x41..=0x5A => {
            out.push((b'A' + (key_only - 0x41) as u8) as char);
            return;
        }
        0x5B => "LWin",
        0x5C => "RWin",
        0x5D => "Apps",
        0x5F => "Sleep",
        0x60..=0x69 => {
            out.push_str("NumPad");
            out.push((b'0' + (key_only - 0x60) as u8) as char);
            return;
        }
        0x6A => "Multiply",
        0x6B => "Add",
        0x6C => "Separator",
        0x6D => "Subtract",
        0x6E => "Decimal",
        0x6F => "Divide",
        0x70..=0x87 => {
            out.push('F');
            out.push_str(&(key_only - 0x6F).to_string());
            return;
        }
        0x90 => "NumLock",
        0x91 => "Scroll",
        0xA0 => "LShiftKey",
        0xA1 => "RShiftKey",
        0xA2 => "LControlKey",
        0xA3 => "RControlKey",
        0xA4 => "LMenu",
        0xA5 => "RMenu",
        0xA6 => "BrowserBack",
        0xA7 => "BrowserForward",
        0xA8 => "BrowserRefresh",
        0xA9 => "BrowserStop",
        0xAA => "BrowserSearch",
        0xAB => "BrowserFavorites",
        0xAC => "BrowserHome",
        0xAD => "VolumeMute",
        0xAE => "VolumeDown",
        0xAF => "VolumeUp",
        0xB0 => "MediaNextTrack",
        0xB1 => "MediaPreviousTrack",
        0xB2 => "MediaStop",
        0xB3 => "MediaPlayPause",
        0xB4 => "LaunchMail",
        0xB5 => "SelectMedia",
        0xB6 => "LaunchApplication1",
        0xB7 => "LaunchApplication2",
        0xBA => "Oem1",
        0xBB => "Oemplus",
        0xBC => "Oemcomma",
        0xBD => "OemMinus",
        0xBE => "OemPeriod",
        0xBF => "OemQuestion",
        0xC0 => "Oemtilde",
        0xDB => "OemOpenBrackets",
        0xDC => "Oem5",
        0xDD => "Oem6",
        0xDE => "Oem7",
        0xDF => "Oem8",
        0xE2 => "OemBackslash",
        0xE5 => "ProcessKey",
        0xE7 => "Packet",
        0xF6 => "Attn",
        0xF7 => "Crsel",
        0xF8 => "Exsel",
        0xF9 => "EraseEof",
        0xFA => "Play",
        0xFB => "Zoom",
        0xFC => "NoName",
        0xFD => "Pa1",
        0xFE => "OemClear",
        _ => return,
    };
    out.push_str(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    // `event.text` delivers the key CHAR for special keys — control
    // codes for editing keys, PUA chars for the rest (i-slint-common
    // key_codes.rs). Regression: the name-only match left every
    // non-printable chord unmapped (-1) in production.
    #[test]
    fn vk_for_text_maps_slint_key_chars() {
        assert_eq!(vk_for_text("\u{0008}"), 8); // Backspace
        assert_eq!(vk_for_text("\u{0009}"), 9); // Tab
        assert_eq!(vk_for_text("\u{000a}"), 13); // Return
        assert_eq!(vk_for_text("\u{001b}"), 27); // Escape
        assert_eq!(vk_for_text("\u{0017}"), 91); // Meta -> LWin
        assert_eq!(vk_for_text("\u{0018}"), 92); // MetaR -> RWin
        assert_eq!(vk_for_text("\u{007f}"), 46); // Delete
        assert_eq!(vk_for_text(" "), 32); // Space (was -1 before)
        assert_eq!(vk_for_text("\u{f700}"), 38); // UpArrow
        assert_eq!(vk_for_text("\u{f703}"), 39); // RightArrow
        assert_eq!(vk_for_text("\u{f704}"), 112); // F1
        assert_eq!(vk_for_text("\u{f70d}"), 121); // F10
        assert_eq!(vk_for_text("\u{f71b}"), 135); // F24
        assert_eq!(vk_for_text("\u{f72c}"), 33); // PageUp
        assert_eq!(vk_for_text("\u{f72d}"), 34); // PageDown
        assert_eq!(vk_for_text("\u{f734}"), 169); // Stop -> BrowserStop
        assert_eq!(vk_for_text("\u{f729}"), 36); // Home
        assert_eq!(vk_for_text("\u{f72b}"), 35); // End
        assert_eq!(vk_for_text("\u{f727}"), 45); // Insert
        assert_eq!(vk_for_text("a"), 65);
        assert_eq!(vk_for_text("F10"), 121); // Key-name form still works
        assert_eq!(vk_for_text(""), -1);
        assert_eq!(vk_for_text("ab"), -1); // multi-char -> unmapped
    }

    // `key_name` is `Keys.ToString()` verbatim (HotkeyControl.Redraw's
    // `_hotkey` arm) — full enum names, flags composites, decimal
    // fallback. NO `Substring(1)` strip: that quirk is only in
    // `Hotkey.GetStringRepresentation` (engine `keys_representation`).
    #[test]
    fn key_name_is_keys_tostring() {
        assert_eq!(key_name(0), "None"); // Keys.None
        assert_eq!(key_name(0x08), "Back"); // was "ack" under the strip
        assert_eq!(key_name(0x0D), "Return"); // was "eturn"
        assert_eq!(key_name(0x21), "PageUp");
        assert_eq!(key_name(0x22), "Next");
        assert_eq!(key_name(0x30), "D0"); // digits keep the D prefix here
        assert_eq!(key_name(0x39), "D9");
        assert_eq!(key_name(0x41), "A");
        assert_eq!(key_name(0x70), "F1");
        assert_eq!(key_name(0x60), "NumPad0");
        assert_eq!(key_name(0xBA), "Oem1");
        assert_eq!(key_name(0xBB), "Oemplus");
        assert_eq!(key_name(0xE2), "OemBackslash");
        assert_eq!(key_name(0xFE), "OemClear");
        // Flags-enum composites and decimal fallbacks (Wine-probed).
        assert_eq!(key_name(7), "LButton, XButton2");
        assert_eq!(key_name(11), "LButton, LineFeed");
        assert_eq!(key_name(64), "64");
        assert_eq!(key_name(255), "LButton, OemClear");
        assert_eq!(key_name(300), "300");
        assert_eq!(key_name(-1), "-1");
        // Above-255: high modifier flags decompose, low part first.
        assert_eq!(key_name(0x10000), "Shift");
        assert_eq!(key_name(0x10041), "A, Shift");
        assert_eq!(key_name(0x60000), "Control, Alt"); // AltGr combo
        assert_eq!(key_name(0x70000), "Shift, Control, Alt");
    }

    // `modifiers_display`: ", "-joined names, Win shown last.
    #[test]
    fn modifiers_display_is_flags_tostring() {
        assert_eq!(modifiers_display(0), "None");
        assert_eq!(modifiers_display(MOD_SHIFT), "Shift");
        assert_eq!(modifiers_display(MOD_CTRL), "Control");
        assert_eq!(modifiers_display(MOD_ALT), "Alt");
        assert_eq!(modifiers_display(MOD_CTRL | MOD_ALT), "Control, Alt");
        assert_eq!(
            modifiers_display(MOD_SHIFT | MOD_CTRL | MOD_ALT),
            "Shift, Control, Alt"
        );
        // Win is a real armed modifier — never dropped from the label.
        assert_eq!(modifiers_display(MOD_WIN), "Win");
        assert_eq!(modifiers_display(MOD_SHIFT | MOD_WIN), "Shift, Win");
        assert_eq!(
            modifiers_display(MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_WIN),
            "Shift, Control, Alt, Win"
        );
    }

    // `redraw_text` ports HotkeyControl.Redraw's programmatic path.
    #[test]
    fn redraw_text_matches_redraw_arms() {
        assert_eq!(redraw_text(0, 0), "None");
        assert_eq!(redraw_text(91, 0), "None"); // LWin
        assert_eq!(redraw_text(92, MOD_CTRL), "None"); // RWin
        assert_eq!(redraw_text(0x58, 0), "X");
        assert_eq!(redraw_text(0x30, 0), "D0");
        assert_eq!(redraw_text(0x08, 0), "Back");
        assert_eq!(redraw_text(0x58, MOD_CTRL | MOD_ALT), "Control, Alt + X");
        assert_eq!(
            redraw_text(0x58, MOD_SHIFT | MOD_CTRL | MOD_ALT),
            "Shift, Control, Alt + X"
        );
        // Modifier key as _hotkey is zeroed -> key part "None".
        assert_eq!(redraw_text(16, MOD_SHIFT), "Shift + None");
        assert_eq!(redraw_text(17, MOD_CTRL), "Control + None");
        assert_eq!(redraw_text(18, MOD_ALT), "Alt + None");
        // Win-only and Win-combined chords show the Win modifier.
        assert_eq!(redraw_text(0x58, MOD_WIN), "Win + X");
        assert_eq!(redraw_text(0x58, MOD_CTRL | MOD_WIN), "Control, Win + X");
    }

    // menu_label mirrors KeysConverter.ConvertToString, probed from the
    // reference's .NET Framework 4.x System.Windows.Forms.dll.
    #[test]
    fn menu_label_matches_keysconverter() {
        assert_eq!(menu_label(0, 0), "");
        assert_eq!(menu_label(0x58, MOD_CTRL), "Ctrl+X");
        // Modifier order is Ctrl, Alt, Shift — not Shift, Ctrl, Alt.
        assert_eq!(
            menu_label(0x58, MOD_SHIFT | MOD_CTRL | MOD_ALT),
            "Ctrl+Alt+Shift+X"
        );
        assert_eq!(menu_label(0x0D, MOD_CTRL | MOD_ALT), "Ctrl+Alt+Enter");
        assert_eq!(menu_label(0x70, MOD_SHIFT), "Shift+F1");
        // Converter key names differ from the editor's GetStringRepresentation.
        assert_eq!(menu_label(0x0D, 0), "Enter");
        assert_eq!(menu_label(0x2D, 0), "Ins");
        assert_eq!(menu_label(0x2E, 0), "Del");
        assert_eq!(menu_label(0x21, 0), "PgUp");
        assert_eq!(menu_label(0x22, 0), "PgDn");
        assert_eq!(menu_label(0x14, 0), "Capital");
        assert_eq!(menu_label(0x2C, 0), "PrintScreen");
        assert_eq!(menu_label(0xBA, 0), "Oem1");
        assert_eq!(menu_label(0xDB, 0), "OemOpenBrackets");
        assert_eq!(menu_label(0xDC, 0), "Oem5");
        assert_eq!(menu_label(0x6A, 0), "Multiply");
        assert_eq!(menu_label(0x6E, 0), "Decimal");
        assert_eq!(menu_label(0xA0, 0), "LShiftKey");
        assert_eq!(menu_label(0xB5, 0), "SelectMedia");
        // Win modifier is named, not collapsed into the key term.
        assert_eq!(menu_label(0x58, MOD_WIN), "Win+X");
        assert_eq!(menu_label(0x70, MOD_WIN), "Win+F1");
        assert_eq!(menu_label(0x58, MOD_WIN | MOD_CTRL), "Ctrl+Win+X");
        // VKs with no Keys member leave a trailing '+' after modifiers.
        assert_eq!(menu_label(0x07, MOD_CTRL), "Ctrl+");
    }

    // ------------------------------------------------------------------
    // T11 (audit w4 §5): hotkey VK coverage table.
    //
    // AC31 / AZ18 (docs/internal design notes): Slint's `Key` enum cannot express
    // numpad VKs 96-111, media/volume/browser VKs 166-183 (except the single
    // `Back` alias -> 166), launch keys, IME/OEM extras, etc. Those chords
    // are bindable in the specified behaviour HotkeyControl but can NEVER arrive as
    // `event.text` through the Slint control — the tests below pin exactly
    // which text keys DO map and which return -1, so the platform gap is
    // documented in code, not folklore.
    // ------------------------------------------------------------------

    /// Every named `Key` arm of `vk_for_text` (the string-name half; the
    /// char/printable half is covered separately). Kept as an explicit
    /// table so adding/removing a Slint `Key` mapping is a deliberate
    /// diff, not a silent drift.
    #[test]
    fn vk_for_text_named_key_table() {
        let cases: &[(&str, i32)] = &[
            ("Backspace", 8),
            ("Tab", 9),
            ("Backtab", 9),
            ("Return", 13),
            ("Escape", 27),
            ("Delete", 46),
            // Generic modifier VKs (reference-verified: L and R physical keys
            // both report 16/17/18; only AltGr keeps VK_RMENU 165).
            ("Shift", 16),
            ("ShiftR", 16),
            ("Control", 17),
            ("ControlR", 17),
            ("Alt", 18),
            ("AltGr", 165),
            ("CapsLock", 20),
            ("Meta", 91),   // VK_LWIN
            ("MetaR", 92),  // VK_RWIN
            ("Space", 32),
            ("UpArrow", 38),
            ("DownArrow", 40),
            ("LeftArrow", 37),
            ("RightArrow", 39),
            ("Insert", 45),
            ("Home", 36),
            ("End", 35),
            ("PageUp", 33),
            ("PageDown", 34),
            ("ScrollLock", 145),
            ("Pause", 19),
            ("SysReq", 44), // PrintScreen
            ("Stop", 169),  // BrowserStop (XF86Stop), not MediaStop
            ("Menu", 93),   // Apps / ContextMenu
            ("Back", 166),  // BrowserBack
        ];
        for &(text, vk) in cases {
            assert_eq!(vk_for_text(text), vk, "vk_for_text({text:?})");
        }
        // F1..F24 -> VK 112..135 (Slint PUA range U+F704..=U+F71B).
        for f in 1..=24 {
            assert_eq!(vk_for_text(&format!("F{f}")), 111 + f, "F{f}");
        }
        // Stop round-trips through both renderers as BrowserStop.
        assert_eq!(key_name(vk_for_text("Stop")), "BrowserStop");
        assert_eq!(menu_label(vk_for_text("Stop"), 0), "BrowserStop");
    }

    /// Printable-key half of `vk_for_text`: US-layout VKs for letters,
    /// digits and shifted punctuation variants.
    #[test]
    fn vk_for_text_printable_table() {
        // Letters map case-insensitively (winit reports the unshifted
        // char; the shifted variant is accepted as a fallback).
        for (i, c) in (b'a'..=b'z').enumerate() {
            assert_eq!(vk_for_text(&(c as char).to_string()), 65 + i as i32);
            assert_eq!(vk_for_text(&(c.to_ascii_uppercase() as char).to_string()), 65 + i as i32);
        }
        // Top-row digits, unshifted and shifted.
        let digit_cases: &[(char, i32)] = &[
            ('0', 48), (')', 48), ('1', 49), ('!', 49), ('2', 50), ('@', 50),
            ('3', 51), ('#', 51), ('4', 52), ('$', 52), ('5', 53), ('%', 53),
            ('6', 54), ('^', 54), ('7', 55), ('&', 55), ('8', 56), ('*', 56),
            ('9', 57), ('(', 57),
        ];
        for &(c, vk) in digit_cases {
            assert_eq!(vk_for_text(&c.to_string()), vk, "char {c:?}");
        }
        // US punctuation, unshifted + shifted pair -> OEM VK.
        let punct_cases: &[(char, i32)] = &[
            ('`', 192), ('~', 192),
            ('-', 189), ('_', 189),
            ('=', 187), ('+', 187),
            ('[', 219), ('{', 219),
            (']', 221), ('}', 221),
            ('\\', 220), ('|', 220),
            (';', 186), (':', 186),
            ('\'', 222), ('"', 222),
            (',', 188), ('<', 188),
            ('.', 190), ('>', 190),
            ('/', 191), ('?', 191),
        ];
        for &(c, vk) in punct_cases {
            assert_eq!(vk_for_text(&c.to_string()), vk, "char {c:?}");
        }
        // Non-ASCII / multi-byte input: `t.as_bytes().len() == 1` fails
        // -> -1. Layout-mapped chars outside the US table are unmapped.
        assert_eq!(vk_for_text("é"), -1);
        assert_eq!(vk_for_text("€"), -1);
        assert_eq!(vk_for_text("😀"), -1);
    }

    /// AC31/AZ18 pin: VKs the specified behaviour HotkeyControl can bind but Slint's
    /// `Key` enum cannot express. `vk_for_text` MUST return -1 for every
    /// one of these name spellings (no such `Key` variant exists), and no
    /// single char maps to their VKs — they are undeliverable through the
    /// capture control even though `key_name`/`menu_label` can still
    /// RENDER them for `.mcr`-loaded bindings.
    #[test]
    fn vk_for_text_undeliverable_vks_ac31() {
        // Numpad 96-111: Slint has no NumPad Key names; winit delivers
        // numpad digits as the same '0'..'9' chars as top-row keys, so a
        // physical numpad press binds VK 48-57, never 96-105.
        for name in [
            "NumPad0", "NumPad1", "NumPad2", "NumPad3", "NumPad4",
            "NumPad5", "NumPad6", "NumPad7", "NumPad8", "NumPad9",
            "Multiply", "Add", "Separator", "Subtract", "Decimal", "Divide",
        ] {
            assert_eq!(vk_for_text(name), -1, "{name} must be undeliverable");
        }
        // Media / volume / browser / launch VKs 166-183. Only `Back`
        // (166 BrowserBack) and `Stop` (169 BrowserStop, pinned in the
        // named table above) survive, under those Slint names — the
        // .NET spellings below have no Key variant.
        for name in [
            "BrowserForward", "BrowserRefresh", "BrowserStop",
            "BrowserSearch", "BrowserFavorites", "BrowserHome",
            "VolumeMute", "VolumeDown", "VolumeUp",
            "MediaNextTrack", "MediaPreviousTrack", "MediaStop",
            "MediaPlayPause", "LaunchMail", "SelectMedia",
            "LaunchApplication1", "LaunchApplication2",
        ] {
            assert_eq!(vk_for_text(name), -1, "{name} must be undeliverable");
        }
        // OEM / IME / legacy VKs with no Slint Key variant.
        for name in [
            "NumLock", "PrintScreen", "ContextMenu", // Slint names: none / SysReq / Menu
            "Oem1", "Oem5", "OemBackslash", "ProcessKey", "Packet",
            "Attn", "Crsel", "Exsel", "EraseEof", "Play", "Zoom",
            "NoName", "Pa1", "OemClear", "Sleep", "Select", "Execute",
            "Help", "LineFeed", "Clear", "KanaMode", "JunjaMode",
            "FinalMode", "HanjaMode", "IMEConvert", "IMENonconvert",
            "IMEAceept", "IMEModeChange", "LShiftKey", "RShiftKey",
            "LControlKey", "RControlKey", "LMenu", "RMenu",
        ] {
            assert_eq!(vk_for_text(name), -1, "{name} must be undeliverable");
        }
        // Alias spellings that exist in .NET (`KeysConverter`,
        // `Keys.ToString`) but NOT as Slint Key names -> -1. This is the
        // capture-side counterpart of the converter aliases pinned in
        // `menu_label_converter_alias_spellings` below.
        assert_eq!(vk_for_text("Enter"), -1); // Slint calls it "Return"
        assert_eq!(vk_for_text("PgUp"), -1); // Slint calls it "PageUp"
        assert_eq!(vk_for_text("Ins"), -1); // Slint calls it "Insert"
        assert_eq!(vk_for_text("Del"), -1); // Slint calls it "Delete"
        // Renderable-but-undeliverable proof: the engine-side tables know
        // these VKs; the capture path can never produce them.
        assert_eq!(key_name(0x61), "NumPad1");
        assert_eq!(key_name(0xAF), "VolumeUp");
        assert_eq!(key_name(0xB7), "LaunchApplication2");
        assert_eq!(menu_label(0x61, 0), "NumPad1");
        assert_eq!(menu_label(0xAF, 0), "VolumeUp");
    }

    /// `slint_key_char_vk` boundary pins — the production `event.text`
    /// delivers key CHARS, not `Key` names. Covers the PUA ranges at both
    /// ends (F1=U+F704 .. F24=U+F71B; F25=U+F71C is commented out in
    /// i-slint-common key_codes.rs -> None) and every control-code arm.
    #[test]
    fn slint_key_char_vk_boundaries() {
        // Control-code arms (editing + modifier chars).
        assert_eq!(slint_key_char_vk('\u{0008}'), Some(8)); // Backspace
        assert_eq!(slint_key_char_vk('\u{0009}'), Some(9)); // Tab
        assert_eq!(slint_key_char_vk('\u{0019}'), Some(9)); // Backtab -> Tab VK
        assert_eq!(slint_key_char_vk('\u{000a}'), Some(13)); // Return
        assert_eq!(slint_key_char_vk('\u{001b}'), Some(27)); // Escape
        assert_eq!(slint_key_char_vk('\u{007f}'), Some(46)); // Delete
        assert_eq!(slint_key_char_vk('\u{0010}'), Some(16)); // Shift -> ShiftKey
        assert_eq!(slint_key_char_vk('\u{0015}'), Some(16)); // ShiftR -> ShiftKey
        assert_eq!(slint_key_char_vk('\u{0011}'), Some(17)); // Control -> ControlKey
        assert_eq!(slint_key_char_vk('\u{0016}'), Some(17)); // ControlR -> ControlKey
        assert_eq!(slint_key_char_vk('\u{0012}'), Some(18)); // Alt -> Menu
        assert_eq!(slint_key_char_vk('\u{0013}'), Some(165)); // AltGr -> RMenu
        assert_eq!(slint_key_char_vk('\u{0014}'), Some(20)); // CapsLock
        assert_eq!(slint_key_char_vk('\u{0017}'), Some(91)); // Meta -> LWin
        assert_eq!(slint_key_char_vk('\u{0018}'), Some(92)); // MetaR -> RWin
        assert_eq!(slint_key_char_vk('\u{0020}'), Some(32)); // Space
        // PUA navigation/editing arms.
        assert_eq!(slint_key_char_vk('\u{f700}'), Some(38)); // UpArrow
        assert_eq!(slint_key_char_vk('\u{f701}'), Some(40)); // DownArrow
        assert_eq!(slint_key_char_vk('\u{f702}'), Some(37)); // LeftArrow
        assert_eq!(slint_key_char_vk('\u{f703}'), Some(39)); // RightArrow
        assert_eq!(slint_key_char_vk('\u{f727}'), Some(45)); // Insert
        assert_eq!(slint_key_char_vk('\u{f729}'), Some(36)); // Home
        assert_eq!(slint_key_char_vk('\u{f72b}'), Some(35)); // End
        assert_eq!(slint_key_char_vk('\u{f72c}'), Some(33)); // PageUp
        assert_eq!(slint_key_char_vk('\u{f72d}'), Some(34)); // PageDown
        assert_eq!(slint_key_char_vk('\u{f72f}'), Some(145)); // ScrollLock
        assert_eq!(slint_key_char_vk('\u{f730}'), Some(19)); // Pause
        assert_eq!(slint_key_char_vk('\u{f731}'), Some(44)); // SysReq -> PrintScreen
        // Stop is an ACTIVE key in key_codes.rs (XF86Stop), unlike the
        // commented-out slots below: BrowserStop 169, not MediaStop.
        assert_eq!(slint_key_char_vk('\u{f734}'), Some(169));
        assert_eq!(slint_key_char_vk('\u{f735}'), Some(93)); // Menu -> Apps
        assert_eq!(slint_key_char_vk('\u{f748}'), Some(166)); // Back -> BrowserBack
        // F-key PUA range boundaries: F1..F24 map 112..135.
        assert_eq!(slint_key_char_vk('\u{f704}'), Some(112)); // F1
        assert_eq!(slint_key_char_vk('\u{f70d}'), Some(121)); // F10
        assert_eq!(slint_key_char_vk('\u{f71b}'), Some(135)); // F24
        assert_eq!(slint_key_char_vk('\u{f71c}'), None); // F25: not in Slint table
        assert_eq!(slint_key_char_vk('\u{f6ff}'), None); // below F1
        // PUA slots commented out in key_codes.rs (Begin, PrintScreen
        // direct, Select, Execute, Help, ...) deliver no event.
        assert_eq!(slint_key_char_vk('\u{f72a}'), None); // Begin
        assert_eq!(slint_key_char_vk('\u{f72e}'), None); // PrintScreen (use SysReq)
        assert_eq!(slint_key_char_vk('\u{f741}'), None); // Select
        assert_eq!(slint_key_char_vk('\u{f746}'), None); // Help
        // Printable chars return None here — the ASCII table in
        // `vk_for_text` handles them.
        assert_eq!(slint_key_char_vk('a'), None);
        assert_eq!(slint_key_char_vk('A'), None);
        assert_eq!(slint_key_char_vk('5'), None);
    }

    /// Modifier-only capture must drop AltGr (VK_RMENU 165) like the
    /// generic Shift/Control/Menu VKs: `vk_for_text` maps AltGr to 165,
    /// so if the Slint control's drop arm omits it, a bare AltGr press
    /// commits a real "RMenu" chord and OK binds the action to AltGr
    /// alone (key-release only clears an empty chord). The capture
    /// logic lives in `hotkey_control.slint`, so pin its drop condition
    /// by source scan (the established pattern for Slint-only logic).
    #[test]
    fn altgr_only_capture_is_dropped_like_other_modifiers() {
        assert_eq!(vk_for_text("AltGr"), 165);
        let slint = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hotkey_control.slint"),
        )
        .unwrap();
        assert!(
            slint.contains("root.vk-code == 165"),
            "hotkey_control.slint modifier-only drop arm must include \
             VK_RMENU (165), or AltGr alone commits as a chord"
        );
    }

    /// The Stop key (XF86Stop) captures as BrowserStop (169): the
    /// Rust mirror maps it, but the production capture table in
    /// `hotkey_control.slint` omitted it, so pressing Stop in the
    /// Edit Hotkey field was swallowed as an unmapped key and the
    /// chord could never be bound. Pin the Slint arm by source
    /// scan (the established pattern for Slint-only logic).
    #[test]
    fn stop_key_capture_maps_to_browser_stop() {
        assert_eq!(vk_for_text("Stop"), 169);
        assert_eq!(vk_for_text("\u{f734}"), 169);
        let slint = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hotkey_control.slint"),
        )
        .unwrap();
        assert!(
            slint.contains("if (t == Key.Stop) { return 169; }"),
            "hotkey_control.slint vk-for-text must map Key.Stop to \
             BrowserStop (169), or the Stop key is swallowed unmapped"
        );
    }

    /// Meta (Win/Super/Command) captures as the Win modifier: the
    /// control stores flag 8 and labels it, a bare Meta press is a
    /// modifier-only "Win + None" (never an invisible vk 91/92
    /// binding, never the bare key), and Win+Enter/Win+Escape reach
    /// the control instead of committing/cancelling the dialog.
    /// The capture logic lives in Slint, so pin it by source scan
    /// (the established pattern for Slint-only logic).
    #[test]
    fn meta_capture_assigns_win_modifier() {
        assert_eq!(vk_for_text("Meta"), 91);
        assert_eq!(vk_for_text("MetaR"), 92);
        assert_eq!(vk_for_text("x"), 88);
        let slint = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hotkey_control.slint"),
        )
        .unwrap();
        assert!(
            slint.contains("root.win-modifier = event.modifiers.meta;"),
            "hotkey_control.slint must capture Meta as the Win modifier"
        );
        assert!(
            slint.contains("(root.win-modifier ? 8 : 0)"),
            "captured Win must commit as modifier flag 8"
        );
        assert!(
            slint.contains("root.modifier-flags = Math.mod(mods, 16);"),
            "programmatic load must keep the Win bit"
        );
        assert!(
            !slint.contains("if (event.modifiers.meta) {"),
            "Meta presses must not be rejected as invalid chords"
        );
        let base = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/edit_dialog_base.slint"),
        )
        .unwrap();
        assert!(
            base.contains(
                "&& !event.modifiers.shift && !event.modifiers.meta) {\n            root.cancel();"
            ),
            "Win+Escape must reach the capture control, not cancel"
        );
    }

    /// A modifier-only (or invalid-key) press is transient capture
    /// state: it writes `modifier-flags` through the two-way binding
    /// immediately, and only `key-released` settled it back to
    /// "None". If focus leaves mid-hold — click another field or OK
    /// while still holding Ctrl, window deactivation (Alt+Tab) with
    /// the release landing in the other app — no release is ever
    /// delivered to the control, so the partial chord stayed latched
    /// ("Control + None" with nothing held) and OK persisted a
    /// modifier-only binding (vk 0, mods Ctrl). Focus loss must
    /// settle the transient exactly like the all-released key-up,
    /// but only for state a capture actually produced
    /// (`mods-keys-valid`/`win-valid`), so merely tabbing through a
    /// programmatically loaded field mutates nothing. The capture
    /// logic lives in Slint, so pin it by source scan (the
    /// established pattern for Slint-only logic).
    #[test]
    fn modifier_only_transient_settles_on_focus_loss() {
        let slint = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hotkey_control.slint"),
        )
        .unwrap();
        assert!(
            slint.contains("function settle-transient()"),
            "hotkey_control.slint must factor the transient settle \
             shared by key-release and focus loss"
        );
        assert!(
            slint.contains("root.vk-code == 0 && (root.mods-keys-valid || root.win-valid)"),
            "settle must only clear a captured transient (vk 0 with \
             captured modifier state), never a loaded field the user \
             merely tabbed through or a committed chord"
        );
        assert!(
            slint.contains(
                "changed has-focus => {\n            if (!self.has-focus) {\n                root.settle-transient();"
            ),
            "losing focus mid-hold (click away / OK / deactivation) \
             must settle the modifier-only transient, since the \
             key-release then lands outside the control"
        );
        assert!(
            slint.matches("root.settle-transient();").count() >= 2,
            "both key-released and focus loss must settle through \
             the shared path"
        );
    }

    /// `push_keys_converter_name`/`menu_label` alias spellings — the
    /// `KeysConverter.ConvertToString` names differ from BOTH
    /// `Keys.ToString` (`key_name`) and the Slint `Key` names. Spot-check
    /// the divergent spellings plus the no-member VKs that append nothing.
    #[test]
    fn menu_label_converter_alias_spellings() {
        // Return key: converter says "Enter", Keys.ToString says
        // "Return", Slint Key name is "Return". Three spellings, one VK.
        assert_eq!(menu_label(0x0D, 0), "Enter");
        assert_eq!(key_name(0x0D), "Return");
        assert_eq!(vk_for_text("Return"), 13);
        assert_eq!(vk_for_text("Enter"), -1); // not a Slint Key name
        // Navigation/editing aliases: PgUp/PgDn/Ins/Del vs
        // PageUp/Next/Insert/Delete in the other two tables.
        assert_eq!(menu_label(0x21, 0), "PgUp");
        assert_eq!(key_name(0x21), "PageUp");
        assert_eq!(menu_label(0x22, 0), "PgDn");
        assert_eq!(key_name(0x22), "Next"); // not "PageDown"!
        assert_eq!(menu_label(0x2D, 0), "Ins");
        assert_eq!(key_name(0x2D), "Insert");
        assert_eq!(menu_label(0x2E, 0), "Del");
        assert_eq!(key_name(0x2E), "Delete");
        // Modifier-as-key names: converter uses the *Key suffixes.
        assert_eq!(menu_label(0x10, 0), "ShiftKey");
        assert_eq!(menu_label(0x11, 0), "ControlKey");
        assert_eq!(menu_label(0x12, 0), "Menu");
        assert_eq!(menu_label(0xA0, 0), "LShiftKey");
        assert_eq!(menu_label(0xA4, 0), "LMenu");
        assert_eq!(menu_label(0xA5, 0), "RMenu"); // AltGr's VK
        // OEM names: converter mixes "Oem1/Oemplus/...(lowercase m)"
        // with "OemOpenBrackets/OemBackslash" — pinned verbatim.
        assert_eq!(menu_label(0xBA, 0), "Oem1");
        assert_eq!(menu_label(0xBB, 0), "Oemplus");
        assert_eq!(menu_label(0xBC, 0), "Oemcomma");
        assert_eq!(menu_label(0xBD, 0), "OemMinus");
        assert_eq!(menu_label(0xBE, 0), "OemPeriod");
        assert_eq!(menu_label(0xBF, 0), "OemQuestion");
        assert_eq!(menu_label(0xC0, 0), "Oemtilde");
        assert_eq!(menu_label(0xDB, 0), "OemOpenBrackets");
        assert_eq!(menu_label(0xDC, 0), "Oem5");
        assert_eq!(menu_label(0xDD, 0), "Oem6");
        assert_eq!(menu_label(0xDE, 0), "Oem7");
        assert_eq!(menu_label(0xDF, 0), "Oem8");
        assert_eq!(menu_label(0xE2, 0), "OemBackslash");
        // Numpad + F-range + media names render fine even though the
        // capture path can never produce them (AC31).
        assert_eq!(menu_label(0x60, 0), "NumPad0");
        assert_eq!(menu_label(0x69, 0), "NumPad9");
        assert_eq!(menu_label(0x6F, 0), "Divide");
        assert_eq!(menu_label(0x7C, 0), "F13"); // 0x70..=0x87 -> F1..F24
        assert_eq!(menu_label(0x87, 0), "F24");
        assert_eq!(menu_label(0xAF, 0), "VolumeUp");
        assert_eq!(menu_label(0xB3, 0), "MediaPlayPause");
        assert_eq!(menu_label(0xAC, 0), "BrowserHome");
        assert_eq!(menu_label(0xB7, 0), "LaunchApplication2");
        // VKs with NO Keys member: converter appends nothing, so a bare
        // chord renders "" and a modified one keeps the trailing '+'.
        // (0x07 unassigned; 0x16 sits between KanaMode 0x15 and
        // JunjaMode 0x17 with no member of its own.)
        assert_eq!(menu_label(0x07, 0), "");
        assert_eq!(menu_label(0x16, 0), "");
        assert_eq!(menu_label(0x16, MOD_CTRL), "Ctrl+");
        // Modifier order stays Ctrl, Alt, Shift regardless of input order.
        assert_eq!(menu_label(0x2D, MOD_SHIFT | MOD_ALT), "Alt+Shift+Ins");
        assert_eq!(menu_label(0x0D, MOD_CTRL | MOD_SHIFT), "Ctrl+Shift+Enter");
    }
}
