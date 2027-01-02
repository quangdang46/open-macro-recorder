use serde::{Deserialize, Serialize};

/// Port of the specification `Rect` — left/top/right/bottom edge semantics,
/// matching System.Drawing.Rectangle usage in the specified behaviour.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const EMPTY: Rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };

    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn x(self) -> i32 {
        self.left
    }
    pub const fn y(self) -> i32 {
        self.top
    }
    pub const fn width(self) -> i32 {
        // wrapping: MOVE WINDOW stores `L:T:W:H` as wrapping edges
        // (`right = l.wrapping_add(w)`); wrapping_sub hands back the
        // parsed W even through i32 overflow, matching C#
        // `Rectangle.Width`'s stored value under unchecked arithmetic.
        self.right.wrapping_sub(self.left)
    }
    pub const fn height(self) -> i32 {
        self.bottom.wrapping_sub(self.top)
    }

    /// Specified `IsEmpty` quirk: true only when ALL edges are zero.
    pub const fn is_empty(self) -> bool {
        self.left == 0 && self.top == 0 && self.right == 0 && self.bottom == 0
    }

    /// Specified `Ext.GetRectangle(top, left, bottom, right)` argument order.
    pub const fn from_edges(top: i32, left: i32, bottom: i32, right: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Inclusive on ALL edges including right/bottom — deliberate: both
    /// C# call sites hand-roll `x <= rect.Right && y <= rect.Bottom`
    /// (`FindImageCommand.IsPointWihtinRect`, `RecordForm` relative-coords)
    /// against exclusive-edge bounds, so the one-past-edge pixel counts
    /// as inside. Do NOT "fix" to `<`.
    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

/// Port of the specification `MouseEventCodes`. `Click`/`RightClick` are synthetic
/// (-1/-2) and never appear on the wire as raw values. `Other` covers the
/// `Enum.Parse` numeric escape: `(MouseEventCodes)999` stores the raw
/// value, `ToString()` emits the number and playback ignores it — exactly
/// like an undefined enum member in C#.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum MouseEventCodes {
    // Discriminants are auto-assigned (the specified values live in `value()` —
    // explicit ones would collide with `Other`'s implicit tag).
    LeftButtonDown,
    LeftButtonUp,
    Move,
    Wheel,
    HorizontalWheel,
    RightButtonDown,
    RightButtonUp,
    MiddleButtonDown,
    MiddleButtonUp,
    Click,
    RightClick,
    /// Undefined discriminant reached via numeric `Enum.Parse` input
    /// (e.g. `Mouse : 1 : 2 : 999`).
    Other(i32),
}

impl MouseEventCodes {
    /// The C# discriminant — `Other(v)` carries `v`.
    pub const fn value(self) -> i32 {
        match self {
            Self::LeftButtonDown => 513,
            Self::LeftButtonUp => 514,
            Self::Move => 512,
            Self::Wheel => 522,
            Self::HorizontalWheel => 526,
            Self::RightButtonDown => 516,
            Self::RightButtonUp => 517,
            Self::MiddleButtonDown => 519,
            Self::MiddleButtonUp => 520,
            Self::Click => -1,
            Self::RightClick => -2,
            Self::Other(v) => v,
        }
    }

    /// `c.ToString()` — the variant name used in .mcr files; undefined
    /// numeric values render as the decimal number, like `Enum.ToString`.
    pub fn name(self) -> String {
        match self {
            Self::LeftButtonDown => "LeftButtonDown".to_string(),
            Self::LeftButtonUp => "LeftButtonUp".to_string(),
            Self::Move => "Move".to_string(),
            Self::Wheel => "Wheel".to_string(),
            Self::HorizontalWheel => "HorizontalWheel".to_string(),
            Self::RightButtonDown => "RightButtonDown".to_string(),
            Self::RightButtonUp => "RightButtonUp".to_string(),
            Self::MiddleButtonDown => "MiddleButtonDown".to_string(),
            Self::MiddleButtonUp => "MiddleButtonUp".to_string(),
            Self::Click => "Click".to_string(),
            Self::RightClick => "RightClick".to_string(),
            Self::Other(v) => v.to_string(),
        }
    }

    /// Port of `MouseCommand.GetMouseCodeByEventName`
    /// (`(MouseEventCodes)Enum.Parse(typeof(MouseEventCodes), eventName)`):
    /// numeric strings parse to their discriminant (defined or `Other`),
    /// and only `ArgumentException` falls back to `LeftButtonDown`.
    /// Member names additionally match ASCII-case-insensitively (with
    /// padding trimmed), the same hand-authored-line tolerance the
    /// keyboard event parser applies: a lowercase `move`/`wheel` field
    /// must not silently become `LeftButtonDown`, a button press with
    /// no release. An out-of-i32-range number throws
    /// `OverflowException` in C# — NOT caught — so it is a parse `Err` here.
    /// .NET's numeric path is `Convert.ChangeType` → decimal `int.Parse`:
    /// `0x` hex literals are NOT accepted (they fall to the name lookup and
    /// become `LeftButtonDown`).
    fn from_discriminant(v: i32) -> Self {
        match v {
            513 => Self::LeftButtonDown,
            514 => Self::LeftButtonUp,
            512 => Self::Move,
            522 => Self::Wheel,
            526 => Self::HorizontalWheel,
            516 => Self::RightButtonDown,
            517 => Self::RightButtonUp,
            519 => Self::MiddleButtonDown,
            520 => Self::MiddleButtonUp,
            -1 => Self::Click,
            -2 => Self::RightClick,
            _ => Self::Other(v),
        }
    }

    /// Discriminant for a member NAME (the same table the whole-string
    /// name lookup uses), ASCII-case-insensitive per the tolerance
    /// above; `None` for non-members — inside a comma list an unknown
    /// element is an ArgumentException for the WHOLE value.
    fn name_discriminant(name: &str) -> Option<i32> {
        const MEMBERS: [(&str, i32); 11] = [
            ("LeftButtonDown", 513),
            ("LeftButtonUp", 514),
            ("Move", 512),
            ("Wheel", 522),
            ("HorizontalWheel", 526),
            ("RightButtonDown", 516),
            ("RightButtonUp", 517),
            ("MiddleButtonDown", 519),
            ("MiddleButtonUp", 520),
            ("Click", -1),
            ("RightClick", -2),
        ];
        MEMBERS
            .iter()
            .find(|(member, _)| name.eq_ignore_ascii_case(member))
            .map(|(_, discriminant)| *discriminant)
    }

    /// Resolve one comma-list element to its i32 discriminant: decimal
    /// numeric (i32 range) or member name. `Err(overflow)` propagates
    /// like .NET's uncaught `OverflowException`; `Ok(None)` marks the
    /// ArgumentException case (unknown name) which the caller maps to
    /// the `LeftButtonDown` fallback for the whole value.
    fn element_discriminant(part: &str) -> Result<Option<i32>, String> {
        let p = part.trim();
        if let Ok(v) = p.parse::<i64>() {
            let v = i32::try_from(v).map_err(|_| format!("Enum.Parse overflow `{part}`"))?;
            return Ok(Some(v));
        }
        let digits = p.strip_prefix(['+', '-']).unwrap_or(p);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            // All-digit but i64-overflow -> OverflowException, not a name.
            return Err(format!("Enum.Parse overflow `{part}`"));
        }
        Ok(Self::name_discriminant(p))
    }

    pub fn from_event_name(name: &str) -> Result<Self, String> {
        let trimmed = name.trim();
        // .NET `Enum.Parse` accepts comma-separated lists for ANY enum
        // (not just [Flags]) and bitwise-ORs the discriminant values —
        // "Click, Move" -> -1|512 = -1 -> Click; "Move, Wheel" ->
        // 512|522 = 522 -> Wheel. An unknown element throws
        // ArgumentException -> the same LeftButtonDown catch arm.
        if trimmed.contains(',') {
            let mut acc: i32 = 0;
            for part in trimmed.split(',') {
                match Self::element_discriminant(part)? {
                    Some(v) => acc |= v,
                    None => return Ok(Self::LeftButtonDown),
                }
            }
            return Ok(Self::from_discriminant(acc));
        }
        // .NET `int.Parse` inside `Enum.Parse` throws OverflowException
        // (uncaught) for out-of-int-range numerics — including values
        // beyond i64, which `parse::<i64>` rejects here. Treat an
        // all-digit (optional sign) string that failed i64 as the same
        // parse error rather than falling through to LeftButtonDown.
        let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
        if !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && trimmed.parse::<i64>().is_err()
        {
            return Err(format!("Enum.Parse overflow `{name}`"));
        }
        if let Ok(v) = trimmed.parse::<i64>() {
            let v = i32::try_from(v).map_err(|_| format!("Enum.Parse overflow `{name}`"))?;
            return Ok(Self::from_discriminant(v));
        }
        // ArgumentException -> LeftButtonDown (C# catch arm).
        Ok(Self::name_discriminant(trimmed).map_or(Self::LeftButtonDown, Self::from_discriminant))
    }
}

/// Port of the specification `CoordinatesMode`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatesMode {
    #[default]
    Absolute,
    RelativeToForegroundWnd,
    RelativeToCurrentMousePosition,
}

/// Port of the specification `ClipboardCompareType` — discriminants match the
/// on-disk integer (IfClipboardCommand.ToString writes `(int)CompareType`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ClipboardCompareType {
    #[default]
    Equals = 0,
    Contains = 1,
    GreaterThan = 2,
    Empty = 3,
}

/// Port of the specification `ShutdownType` — discriminants are the .mcr values
/// (ShutDown=1, Reboot=2, LogOff=3, Lock=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ShutdownType {
    ShutDown = 1,
    Reboot = 2,
    LogOff = 3,
    Lock = 4,
}

/// Port of the specification `KeyboardEventType`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum KeyboardEventType {
    #[default]
    KeyUp = 0,
    KeyDown = 1,
    KeyPress = 2,
}

impl KeyboardEventType {
    /// `GetKeybEventByCode` — the variant name used in .mcr files.
    pub fn name(self) -> &'static str {
        match self {
            Self::KeyUp => "KeyUp",
            Self::KeyDown => "KeyDown",
            Self::KeyPress => "KeyPress",
        }
    }

    /// Port of `KeyboardCommand.GetKeybCodeByEventName`, plus
    /// surrounding-whitespace / ASCII-case tolerance for
    /// hand-authored lines: `Keyboard : A : keydown` (or a padded
    /// field from extra spaces around the separator) used to fall
    /// into the catch arm and silently become a KeyUp — the chord
    /// was released instead of pressed. Unknown names still map to
    /// KeyUp, as before.
    pub fn from_event_name(name: &str) -> Self {
        let name = name.trim();
        if name.eq_ignore_ascii_case("KeyDown") || name.eq_ignore_ascii_case("SystemKeyDown") {
            Self::KeyDown
        } else if name.eq_ignore_ascii_case("KeyPress") {
            Self::KeyPress
        } else {
            Self::KeyUp
        }
    }
}

/// Port of `Hotkey.HotkeyModifiers` `[Flags]` (Alt=1, Control=2, Shift=4,
/// Win=8). The C# parser stores the raw `int.Parse` result — including
/// out-of-range values like `300` — so the payload is `i32`, not a
/// truncated bitmask. Key codes are Windows VK codes everywhere.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HotkeyModifiers(pub i32);

impl HotkeyModifiers {
    pub const NONE: Self = Self(0);
    pub const ALT: Self = Self(1);
    pub const CONTROL: Self = Self(2);
    pub const SHIFT: Self = Self(4);
    pub const WIN: Self = Self(8);

    /// `HasFlag` semantics.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The four defined flags only — the form every backend
    /// actually arms. Stored values keep the raw int (the .mcr
    /// parser and hand-edited settings can carry stray bits,
    /// including negative values and the Win32 `MOD_NOREPEAT`
    /// bit 0x4000), but no platform can register those bits:
    /// Win32 `RegisterHotKey` knows only MOD_ALT/CONTROL/SHIFT/
    /// WIN (plus NOREPEAT, which is not a distinct chord), the
    /// X11/Wayland mask mappings drop unknown bits, and the
    /// macOS subset match can never see them held. Chord
    /// collision checks and registration bookkeeping must
    /// therefore compare/register this canonical form, or two
    /// chords that arm identically slip past duplicate checks
    /// and one silently never fires. Comparison/registration
    /// only: stored/displayed values are never rewritten, so
    /// .mcr/settings round-trips keep the raw int.
    pub const fn canonical(self) -> Self {
        Self(self.0 & 0xF)
    }
}

/// Canonical spelling of a hotkey VK for chord-collision
/// comparisons. A few VK pairs name the same physical key, and the
/// platform backends resolve both spellings to one grab: generic
/// Shift/Control/Menu vs their left-hand variants (X11
/// `Shift_L`/`Control_L`/`Alt_L` keysyms, the same Wayland trigger
/// names, the same macOS keycodes) and Print vs Snapshot (the
/// `Print` keysym). Two chords differing only by such a spelling
/// therefore collide effectively — registration is first-wins and
/// one action silently never fires — even though the stored VKs
/// differ. Right-hand variants are distinct keys and stay distinct.
/// Comparison-only: stored/displayed VKs are never rewritten.
pub const fn canonical_hotkey_vk(vk: i32) -> i32 {
    match vk {
        0x10 => 0xA0, // generic Shift -> left Shift
        0x11 => 0xA2, // generic Control -> left Control
        0x12 => 0xA4, // generic Menu -> left Menu (Alt)
        0x2A => 0x2C, // Print -> Snapshot
        _ => vk,
    }
}

/// The chord a backend actually arms for a stored `(vk, mods)`:
/// canonical VK spelling plus canonical modifier mask. Two stored
/// chords with the same effective form are ONE physical chord —
/// registration is first-wins and the loser never fires, however
/// differently the stored values are spelled. Comparison and
/// diagnostic identity only: stored/displayed values are never
/// rewritten, so settings and macro files round-trip unchanged.
pub const fn effective_hotkey_chord(vk: i32, mods: HotkeyModifiers) -> (i32, HotkeyModifiers) {
    (canonical_hotkey_vk(vk), mods.canonical())
}

/// Whether a stored VK can arm as a hotkey at all. VKs are byte
/// codes: `0` is the explicit unbind, and anything outside
/// `1..=255` (negative, or a hand-edited value like 999) is corrupt
/// data — the settings/trailer loaders already drop it to unbound,
/// but a value reaching registration directly must never be handed
/// to a backend: some reject it (leaving the caller believing a
/// chord was attempted) and some accept any VK, planting a dead
/// entry that can never fire. The LWin/RWin codes 91/92 are the
/// same class even though they are in byte range: they are chord
/// modifiers, the capture control can never produce them and
/// renders them as "None", yet an in-memory 91/92 reaching
/// registration directly (a settings/entry snapshot pushed
/// without passing the load/store sanitize) would arm the Win
/// key itself — an invisible binding. Apps (93) and Pause (19)
/// stay armable.
pub const fn is_armable_hotkey_vk(vk: i32) -> bool {
    vk >= 1 && vk <= 255 && vk != 91 && vk != 92
}

/// Whether two stored chords arm as the same physical chord (see
/// [`effective_hotkey_chord`]). An unbound or corrupt VK (see
/// [`is_armable_hotkey_vk`]) arms nothing, so it collides with
/// nothing.
pub const fn hotkey_chords_collide(
    a_vk: i32,
    a_mods: HotkeyModifiers,
    b_vk: i32,
    b_mods: HotkeyModifiers,
) -> bool {
    is_armable_hotkey_vk(a_vk)
        && is_armable_hotkey_vk(b_vk)
        && canonical_hotkey_vk(a_vk) == canonical_hotkey_vk(b_vk)
        && a_mods.canonical().0 == b_mods.canonical().0
}

impl std::ops::BitOr for HotkeyModifiers {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for HotkeyModifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl std::ops::BitAnd for HotkeyModifiers {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

/// Port of `KeyboardCommand.GetKeyByCode` — the full VK->name table used by
/// the .mcr serializer and `hotkey_string`. Unknown codes render as
/// `"KeyCode<n>"`, mirroring the specified fallback.
pub fn key_name_by_vk(vk: i32) -> String {
    let name = match vk {
        8 => "Back",
        9 => "Tab",
        12 => "Clear",
        13 => "Enter",
        160 => "ShiftLeft",
        162 => "ControlLeft",
        161 => "ShiftRight",
        163 => "ControlRight",
        164 => "AltLeft",
        165 => "AltRight",
        18 => "Menu",
        19 => "Pause",
        20 => "Capital",
        27 => "Escape",
        32 => "Space",
        33 => "PageUP",
        34 => "PageDOWN",
        35 => "End",
        36 => "Home",
        37 => "Left",
        38 => "Up",
        39 => "Right",
        40 => "Down",
        41 => "Select",
        42 => "Print",
        43 => "Execute",
        44 => "Snapshot",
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
        91 => "LWindows",
        92 => "RWindows",
        93 => "Apps",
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
        144 => "NumLock",
        145 => "Scroll",
        0 => "none",
        _ => return format!("KeyCode{vk}"),
    };
    name.to_string()
}

/// `Enum.GetName(typeof(Keys), vk)` — the `System.Windows.Forms.Keys`
/// member name for a virtual-key code, used by `Hotkey.GetStringRepresentation`
/// (WAIT FOR USER list column, playback-strip hotkey hints). This is a
/// DIFFERENT table from `key_name_by_vk` (`GetKeyByCode`): e.g. VK 33 is
/// `"Prior"` here but `"PageUP"` there, VK 91 is `"LWin"` vs `"LWindows"`,
/// VK 16/17/18 are `"ShiftKey"`/`"ControlKey"`/`"Menu"`. `None` = no
/// `Keys` member (`GetName` returns null).
pub fn keys_enum_name(vk: i32) -> Option<&'static str> {
    let name = match vk {
        0 => "None",
        1 => "LButton",
        2 => "RButton",
        3 => "Cancel",
        4 => "MButton",
        5 => "XButton1",
        6 => "XButton2",
        8 => "Back",
        9 => "Tab",
        10 => "LineFeed",
        12 => "Clear",
        13 => "Return",
        16 => "ShiftKey",
        17 => "ControlKey",
        18 => "Menu",
        19 => "Pause",
        20 => "Capital",
        21 => "KanaMode",
        23 => "JunjaMode",
        24 => "FinalMode",
        25 => "HanjaMode",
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
        48..=57 => {
            return Some(match vk {
                48 => "D0",
                49 => "D1",
                50 => "D2",
                51 => "D3",
                52 => "D4",
                53 => "D5",
                54 => "D6",
                55 => "D7",
                56 => "D8",
                _ => "D9",
            })
        }
        65..=90 => {
            // Keys.A..Keys.Z are the uppercase ASCII letters.
            return Some(match vk {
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
                _ => "Z",
            });
        }
        91 => "LWin",
        92 => "RWin",
        93 => "Apps",
        95 => "Sleep",
        96..=105 => {
            return Some(match vk {
                96 => "NumPad0",
                97 => "NumPad1",
                98 => "NumPad2",
                99 => "NumPad3",
                100 => "NumPad4",
                101 => "NumPad5",
                102 => "NumPad6",
                103 => "NumPad7",
                104 => "NumPad8",
                _ => "NumPad9",
            });
        }
        106 => "Multiply",
        107 => "Add",
        108 => "Separator",
        109 => "Subtract",
        110 => "Decimal",
        111 => "Divide",
        112..=135 => {
            // F1..F24 contiguous.
            return Some(match vk {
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
                _ => "F24",
            });
        }
        144 => "NumLock",
        145 => "Scroll",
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
        186 => "Oem1",
        187 => "Oemplus",
        188 => "Oemcomma",
        189 => "OemMinus",
        190 => "OemPeriod",
        191 => "OemQuestion",
        192 => "Oemtilde",
        219 => "OemOpenBrackets",
        220 => "Oem5",
        221 => "Oem6",
        222 => "Oem7",
        223 => "Oem8",
        226 => "OemBackslash",
        229 => "ProcessKey",
        231 => "Packet",
        246 => "Attn",
        247 => "Crsel",
        248 => "Exsel",
        249 => "EraseEof",
        250 => "Play",
        251 => "Zoom",
        252 => "NoName",
        253 => "Pa1",
        254 => "OemClear",
        _ => return None,
    };
    Some(name)
}

/// Port of `Hotkey.GetStringRepresentation(keyCode, modifiers)` —
/// `Enum.GetName(Keys)` + `Substring(1)` for vk 48-57 (D0-D9 only;
/// IL-verified `bgt.un` bound in all 3 binaries — the reference
/// `(int)keyCode-48<=9` reads as signed but is an ILSpy artifact)
/// + `Shift+`/`Ctrl+`/`Alt+`/`Windows+` prefixes in that order. Unlike
///   [`hotkey_string`] there is NO `Empty -> "(none)"` shortcut: callers
///   like `WaitForUserCommand.FormatListItemInternal` invoke this directly.
pub fn keys_representation(vk: i32, mods: HotkeyModifiers) -> String {
    let mut name = keys_enum_name(vk).unwrap_or("").to_string();
    if (48..=57).contains(&vk) && !name.is_empty() {
        name = name.chars().skip(1).collect();
    }
    let mut s = String::new();
    if mods.contains(HotkeyModifiers::SHIFT) {
        s += "Shift+";
    }
    if mods.contains(HotkeyModifiers::CONTROL) {
        s += "Ctrl+";
    }
    if mods.contains(HotkeyModifiers::ALT) {
        s += "Alt+";
    }
    if mods.contains(HotkeyModifiers::WIN) {
        s += "Windows+";
    }
    s + &name
}

// ---------------------------------------------------------------------------
// Culture-sensitive string ops (`StringComparison.CurrentCulture`)
// ---------------------------------------------------------------------------
//
// The `StartsWith(string)`/`IndexOf(string)`/`EndsWith(string)` overloads
// used by `MacroCommand.CreateFromCommandString`, `ReadCommandsFromFile`,
// `KeyboardCommand.GetCodeByKey` and `IfClipboardCommand.EvaluateCondition`
// compare with the CURRENT CULTURE's linguistic rules, not ordinally.
// Under en-US (and .NET 8/ICU — verified empirically against `dotnet run`,
// see audit/w4-mcr-fuzz-proposals C1) that means:
//
// * "Collation-ignorable" chars in EITHER string are SKIPPED during the
//   comparison: U+00AD soft hyphen, U+2060 word joiner, U+200B zero-width
//   space, U+FEFF, tag chars, variation selectors, U+0000 NUL, etc. So
//   `"LA\u{AD}BEL".StartsWith("LABEL")` is TRUE and
//   `"Key\u{AD}Code5".IndexOf("KeyCode")` is 0 in C#.
// * Whitespace (NBSP U+00A0, all Unicode spaces, controls) is NOT
//   ignorable — it has a real sort weight.
// * One equivalence class exists for our surface: U+212A KELVIN SIGN
//   compares EQUAL to 'K' (both directions, case-sensitively — 'k' does
//   NOT match). No other probed char equalled an ASCII letter; ligatures
//   (U+FB00 "ff") and fullwidth forms do NOT expand/match.
// * `IndexOf` returns the UTF-16 index of the first NON-IGNORABLE matched
//   char, and callers then do blind `Substring(num + 3)`/`Substring(7)`
//   UTF-16 slices — this implementation reproduces that arithmetic exactly.
//
// `String.op_Equality`/`switch` dispatch stays ordinal (C# string equality
// is ordinal) — only the four comparison entry points below are
// culture-aware.

/// Chars .NET CurrentCulture comparison treats as ignorable (skipped).
/// Empirically probed set (en-US, .NET 8 ICU): every probed
/// default-ignorable format/control char EXCEPT the Hangul fillers
/// U+115F/U+1160/U+3164/U+FFA0 and unassigned tag/variation-selector
/// code points, which keep real weights. NBSP and all whitespace are
/// deliberately absent.
///
/// U+0000 NUL is DELIBERATELY EXCLUDED: ICU treats it as zero-weight
/// (verified: `"a\0b".IndexOf("ab") == 0`), but .NET Framework NLS —
/// the reference's runtime — gives it a real weight
/// (`"a\0b".IndexOf("\0") == 1` there; Microsoft ICU-vs-NLS doc notes
/// .NET Framework prints 3 where .NET 5+/ICU prints 0). Keeping NUL
/// ordinal preserves the UTF-16LE-no-BOM decode behaviour (fixture
/// `52-utf16le-no-bom.mcr` -> every line unknown).
pub(crate) fn is_collation_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{070F}'
            | '\u{08E2}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{13438}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// Canonical form for the per-char comparison under en-US
/// linguistic rules: ordinal, plus the probed U+212A KELVIN SIGN
/// == 'K' equivalence (symmetric). Comparison is equality of
/// canonical forms, so search algorithms may canonicalize both
/// sides up front.
fn culture_canon(c: char) -> char {
    if c == '\u{212A}' {
        'K'
    } else {
        c
    }
}

fn culture_char_eq(hay: char, needle: char) -> bool {
    culture_canon(hay) == culture_canon(needle)
}

/// Port of `String.IndexOf(string)` (CurrentCulture): returns the
/// UTF-16 unit index of the match start — the first NON-IGNORABLE
/// matched char (leading ignorables are not part of the match).
/// `None` when no match. An effectively-empty needle matches at 0,
/// like .NET `IndexOf("")`.
///
/// Knuth-Morris-Pratt over the significant (non-ignorable) chars,
/// streamed: the haystack can be a full clipboard snapshot (tens
/// of MiB) searched for long user text, so neither the O(n*m)
/// rescans of a naive search nor a per-char haystack allocation
/// are acceptable — a repetitive haystack with a near-matching
/// needle hung playback for minutes. Extra memory is O(needle):
/// the failure table plus a ring of the last `needle.len()`
/// significant chars' UTF-16 offsets, which is all a completed
/// match needs to report its start.
pub fn culture_index_of(haystack: &str, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle
        .chars()
        .filter(|&c| !is_collation_ignorable(c))
        .map(culture_canon)
        .collect();
    if needle.is_empty() {
        return Some(0);
    }
    let n = needle.len();
    // KMP failure table: lps[i] = length of the longest proper
    // prefix of needle[..=i] that is also a suffix of it.
    let mut lps = vec![0usize; n];
    let mut len = 0usize;
    for i in 1..n {
        while len > 0 && needle[i] != needle[len] {
            len = lps[len - 1];
        }
        if needle[i] == needle[len] {
            len += 1;
        }
        lps[i] = len;
    }
    let mut offsets = vec![0usize; n];
    let mut matched = 0usize; // significant chars matched so far
    let mut sig_idx = 0usize; // significant chars seen so far
    let mut pos = 0usize; // UTF-16 unit offset of the current char
    for c in haystack.chars() {
        let cur_pos = pos;
        pos += c.len_utf16();
        if is_collation_ignorable(c) {
            continue;
        }
        offsets[sig_idx % n] = cur_pos;
        sig_idx += 1;
        let cc = culture_canon(c);
        while matched > 0 && cc != needle[matched] {
            matched = lps[matched - 1];
        }
        if cc == needle[matched] {
            matched += 1;
            if matched == n {
                // Match covers significant chars
                // [sig_idx - n, sig_idx); its first char's offset
                // is still in the ring (the next write to that
                // slot would be significant char sig_idx itself).
                return Some(offsets[(sig_idx - n) % n]);
            }
        }
    }
    None
}

/// `String.IndexOf(needle) > -1` — the `IfClipboardCommand` Contains and
/// `KeyboardCommand.GetCodeByKey` `KeyCode` checks.
pub fn culture_contains(haystack: &str, needle: &str) -> bool {
    culture_index_of(haystack, needle).is_some()
}

/// `String.StartsWith(string)` (CurrentCulture): the first
/// non-ignorable chars of `haystack` must match `needle` in order
/// (collation-ignorables on either side skipped; Kelvin == 'K').
/// Streamed from the front — callers run this against every macro
/// line (which can carry megabytes of typed text) once per known
/// prefix, so it must stop after `needle` chars instead of
/// materializing the whole haystack.
pub fn culture_starts_with(haystack: &str, needle: &str) -> bool {
    let mut hay = haystack.chars().filter(|&c| !is_collation_ignorable(c));
    needle
        .chars()
        .filter(|&c| !is_collation_ignorable(c))
        .all(|nc| hay.next().is_some_and(|hc| culture_char_eq(hc, nc)))
}

/// `String.EndsWith(string)` (CurrentCulture): the last
/// non-ignorable chars of `haystack` must match `needle` in order.
/// Streamed from the back for the same reason as
/// [`culture_starts_with`].
pub fn culture_ends_with(haystack: &str, needle: &str) -> bool {
    let mut hay = haystack
        .chars()
        .rev()
        .filter(|&c| !is_collation_ignorable(c));
    needle
        .chars()
        .rev()
        .filter(|&c| !is_collation_ignorable(c))
        .all(|nc| hay.next().is_some_and(|hc| culture_char_eq(hc, nc)))
}

/// Byte offset of UTF-16 unit `unit` in `s` — the inverse of
/// `len_utf16` accumulation used by `Substring(n)` callers. A unit
/// landing strictly inside an astral (surrogate-pair) char maps to that
/// char's START: C# would emit a lone surrogate there (unrepresentable
/// in `&str`), and keeping the whole char preserves the downstream
/// "first char is non-ASCII" outcome. `unit` past the end clamps to
/// `s.len()`.
pub(crate) fn utf16_unit_to_byte(s: &str, unit: usize) -> usize {
    let mut pos = 0usize;
    for (byte, c) in s.char_indices() {
        let units = c.len_utf16();
        if unit < pos + units {
            // `unit` inside this char -> its start boundary (exact for
            // BMP where units == 1; char-start for a surrogate's
            // second half, per the doc policy).
            return byte;
        }
        pos += units;
    }
    s.len()
}

/// Byte length of the first `units` UTF-16 code units of `s` (a
/// `Substring(0, n)` boundary). Same surrogate-split policy as
/// [`utf16_unit_to_byte`]: a boundary inside an astral char resolves to
/// that char's start, so the returned slice is always valid UTF-8.
pub(crate) fn utf16_units_prefix_len(s: &str, units: usize) -> usize {
    let mut pos = 0usize;
    for (byte, c) in s.char_indices() {
        let next = pos + c.len_utf16();
        if units <= pos {
            return byte;
        }
        if units < next {
            return byte; // inside this char -> char start
        }
        pos = next;
    }
    s.len()
}

/// `key.Substring(7)` shared by [`vk_by_key_name`] and the strict
/// `.mcr` path: drops the first 7 UTF-16 code units unconditionally
/// (`Substring(7)` after the `IndexOf("KeyCode")` hit — NOT the match
/// position). Surrogate-split tails go through `from_utf16_lossy`,
/// matching [`crate::mcr::substring_utf16`].
pub(crate) fn keycode_tail(key: &str) -> String {
    String::from_utf16_lossy(&key.encode_utf16().skip(7).collect::<Vec<u16>>())
}

/// The tail [`vk_by_key_name`] would parse for the `KeyCode<n>`
/// escape, or `None` when the escape is not recognised. Callers
/// that must tell a recognised `KeyCode0` (VK 0) apart from an
/// unknown name (also VK 0) use this instead of a verbatim
/// `strip_prefix("KeyCode")`, so their recognition matches the
/// lookup exactly: `"\u{212A}eyCode0"` (Kelvin sign for `K`, one
/// UTF-16 unit) is recognised, while a collation-ignorable
/// inserted in the prefix (`"Key\u{AD}Code0"`) shifts the blind
/// 7-unit slice onto `"e0"` and is not — the same rejection an
/// ignorable inside an ordinary name (`"Ent\u{AD}er"`) gets, and
/// the strict `.mcr` path errors on that spelling too.
///
/// Leading padding is trimmed first, like every other key name
/// (`" enter "`): a hand-authored `Keyboard :  KeyCode186 : …`
/// (extra space after the separator) used to shift the blind
/// 7-unit slice onto `"e186"` and abort the whole file. The
/// escape word itself is ASCII-case-insensitive as a prefix
/// (`keycode186`, `KEYCODE186`), again like every other key
/// name — it used to degrade silently to key 0 ("none") and
/// re-save with the intent destroyed. An embedded spelling
/// (`xxkeycode5`) is still not the escape.
pub fn keycode_escape_tail(key: &str) -> Option<String> {
    let key = key.trim_start();
    if culture_contains(key, "KeyCode") {
        return Some(keycode_tail(key));
    }
    // ASCII-case-insensitive prefix: the first 7 bytes spell
    // `keycode` in some case.
    if key
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("keycode"))
    {
        return Some(key[7..].to_string());
    }
    None
}

/// Whether `key` is the recognised unbound spelling: `"none"` (the
/// name `key_name_by_vk` shows for VK 0; the hotkey surfaces show
/// `"None"`). [`vk_by_key_name`] returns 0 for it exactly as for an
/// unknown name, so callers that reject unknown names (the edit
/// dialog, `--abortkey`/`--pausekey`) use this to tell an explicit
/// unbind apart from a typo. Recognition matches the lookup's own
/// name matching — surrounding whitespace (NBSP included) is
/// trimmed and case is ignored, like every other key name
/// (`"enter"`, `"f5"`) — while a collation-ignorable inside the
/// word (`"no\u{AD}ne"`) stays unknown, as in any other name.
pub fn is_unbound_key_name(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case("none")
}

/// Port of `KeyboardCommand.GetCodeByKey` — inverse of `key_name_by_vk`,
/// including the `"KeyCode<n>"` escape and the Return/Enter,
/// Prior/PageUP / Next/PageDOWN and Snapshot/PrintScreen aliases
/// (`PrintScreen` is the name the hotkey surfaces show for VK 44, so a
/// hand-authored `Keyboard : PrintScreen : …` line or `--abortkey
/// PrintScreen` must not silently degrade to key 0 / "none"). The
/// same applies to every other name those surfaces display
/// ([`keys_enum_name`]: `PageUp`, `LWin`, `LShiftKey`, `ShiftKey`,
/// `Oem1`, `VolumeUp`, … — including the bare digit [`keys_representation`]
/// shows for the D0–D9 row, so `Keyboard : 5 : …` is the `5` key, not
/// key 0) and to padded / differently-cased spellings of a known name
/// (`" enter "`, `"f5"`): all resolve to the same VK instead of 0.
/// Spellings neither name table carries but other surfaces show or
/// users commonly type — menu labels `PgUp`/`PgDn`/`Ins`/`Del`,
/// hotkey-capture names `Backspace`/`CapsLock`/`ScrollLock`, `Esc`,
/// `Spacebar`, the bare modifiers `Shift`/`Control`/`Ctrl`/`Alt`
/// and a punctuation key's own unshifted glyph (`;`, `-`, …) —
/// resolve here too, so every entry point (`.mcr` lines, the edit
/// dialog, `--abortkey`/`--pausekey`) accepts the same names; saving
/// and display keep the canonical table spelling.
/// The `KeyCode<n>` escape tolerates ASCII case and leading
/// padding like the names (see [`keycode_escape_tail`]), and a
/// multi-word name may carry its word separators (`Page Up`,
/// `Print Screen`, `Caps Lock`, `page-down` — the spellings
/// keycaps and OS dialogs use) instead of the squashed table
/// form. Unknown names return 0.
pub fn vk_by_key_name(key: &str) -> i32 {
    let vk = vk_by_key_name_unseparated(key);
    if vk != 0 {
        return vk;
    }
    // Separator retry: no table/alias name contains a space,
    // underscore or hyphen, so removing them can only turn a
    // spaced spelling of a known name into that name — never
    // one known name into another. A lone separator squashes
    // to nothing and keeps its exact reading above (`-` is
    // the OEM-minus glyph, `_` stays unknown).
    let squashed: String = key
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .collect();
    if squashed.is_empty() || squashed == key.trim() {
        return 0;
    }
    vk_by_key_name_unseparated(&squashed)
}

/// [`vk_by_key_name`] without the spaced-spelling retry.
fn vk_by_key_name_unseparated(key: &str) -> i32 {
    // `GetCodeByKey`: `key.IndexOf("KeyCode") > -1` (ANY position, not
    // a prefix; culture-sensitive — `Key\u{AD}Code` and `\u{212A}eyCode`
    // match) then `int.Parse(key.Substring(7))` — an absolute UTF-16
    // offset, whitespace-tolerant, and a FormatException on garbage that
    // aborts the .mcr read. This helper is the non-throwing variant used
    // by UI/CLI callers; the strict parse path lives in
    // `command_parsers::key_vk`. Out-of-range/invalid input yields 0.
    if let Some(tail) = keycode_escape_tail(key) {
        if let Ok(parsed) = tail.trim().parse::<i32>() {
            return parsed;
        }
    }
    let key = key.trim();
    // The D0–D9 row displays as the bare digit on the hotkey
    // surfaces (`keys_representation` strips the `D`), so a lone
    // digit is that key's name here. Callers that also accept a
    // numeric VK (`--abortkey`) parse the number first, so their
    // `5` still means VK 5, not D5.
    if key.len() == 1 && key.as_bytes()[0].is_ascii_digit() {
        return 48 + i32::from(key.as_bytes()[0] - b'0');
    }
    // A punctuation key's own unshifted glyph names it, like the
    // bare digit above: neither name table carries a readable name
    // for the OEM keys (the serializer writes `KeyCode186`, the
    // hotkey surfaces show `Oem1`), so `Keyboard : ; : …` — the
    // spelling a hand-authored line, the edit dialog or
    // `--abortkey ';'` naturally uses — degraded to key 0. US-layout
    // OEM codes, as everywhere else in this table. Shifted glyphs
    // (`:`, `?`, `+`, …) are Shift chords, not single keys, and
    // stay unknown.
    let glyph = match key {
        ";" => 186,
        "=" => 187,
        "," => 188,
        "-" => 189,
        "." => 190,
        "/" => 191,
        "`" => 192,
        "[" => 219,
        "\\" => 220,
        "]" => 221,
        "'" => 222,
        _ => 0,
    };
    if glyph != 0 {
        return glyph;
    }
    let exact = match key {
        "Back" => 8,
        "Tab" => 9,
        "Clear" => 12,
        "Return" | "Enter" => 13,
        "ShiftLeft" => 160,
        "ControlLeft" => 162,
        "ShiftRight" => 161,
        "ControlRight" => 163,
        "AltLeft" => 164,
        "AltRight" => 165,
        "Menu" => 18,
        "Pause" => 19,
        "Capital" => 20,
        "Escape" => 27,
        "Space" => 32,
        "Prior" | "PageUP" => 33,
        "Next" | "PageDOWN" => 34,
        "End" => 35,
        "Home" => 36,
        "Left" => 37,
        "Up" => 38,
        "Right" => 39,
        "Down" => 40,
        "Select" => 41,
        "Print" => 42,
        "Execute" => 43,
        "Snapshot" | "PrintScreen" => 44,
        "Insert" => 45,
        "Delete" => 46,
        "Help" => 47,
        "D0" => 48,
        "D1" => 49,
        "D2" => 50,
        "D3" => 51,
        "D4" => 52,
        "D5" => 53,
        "D6" => 54,
        "D7" => 55,
        "D8" => 56,
        "D9" => 57,
        "A" => 65,
        "B" => 66,
        "C" => 67,
        "D" => 68,
        "E" => 69,
        "F" => 70,
        "G" => 71,
        "H" => 72,
        "I" => 73,
        "J" => 74,
        "K" => 75,
        "L" => 76,
        "M" => 77,
        "N" => 78,
        "O" => 79,
        "P" => 80,
        "Q" => 81,
        "R" => 82,
        "S" => 83,
        "T" => 84,
        "U" => 85,
        "V" => 86,
        "W" => 87,
        "X" => 88,
        "Y" => 89,
        "Z" => 90,
        "LWindows" => 91,
        "RWindows" => 92,
        "Apps" => 93,
        "NumPad0" => 96,
        "NumPad1" => 97,
        "NumPad2" => 98,
        "NumPad3" => 99,
        "NumPad4" => 100,
        "NumPad5" => 101,
        "NumPad6" => 102,
        "NumPad7" => 103,
        "NumPad8" => 104,
        "NumPad9" => 105,
        "Multiply" => 106,
        "Add" => 107,
        "Separator" => 108,
        "Subtract" => 109,
        "Decimal" => 110,
        "Divide" => 111,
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
        "NumLock" => 144,
        "Scroll" => 145,
        _ => 0,
    };
    if exact != 0 {
        return exact;
    }
    // Displayed-name aliases and case variants: scan both name
    // tables (the serializer's and the hotkey surfaces') for an
    // ASCII-case-insensitive match. `KeyCode<n>` renderings are
    // excluded so only the escape above resolves them, and the
    // two aliases neither
    // table carries (`Enter`, `Prior`) are checked explicitly.
    if key.eq_ignore_ascii_case("Enter") {
        return 13;
    }
    if key.eq_ignore_ascii_case("Prior") {
        return 33;
    }
    // Spellings neither name table carries (see the doc comment):
    // menu labels, hotkey-capture names and common/bare-modifier
    // spellings. This is the single alias table every entry point
    // shares; none of these collide with a table name, so checking
    // them before the scan changes nothing for canonical spellings.
    let alias = match key.to_ascii_lowercase().as_str() {
        "pgup" => 33,
        "pgdn" => 34,
        "ins" => 45,
        "del" => 46,
        "backspace" => 8,
        "capslock" => 20,
        "scrolllock" => 145,
        "esc" => 27,
        "spacebar" => 32,
        "shift" => 16,
        "control" | "ctrl" => 17,
        "alt" => 18,
        _ => 0,
    };
    if alias != 0 {
        return alias;
    }
    for vk in 0..=255 {
        let canonical = key_name_by_vk(vk);
        if !canonical.starts_with("KeyCode") && canonical.eq_ignore_ascii_case(key) {
            return vk;
        }
        if let Some(displayed) = keys_enum_name(vk) {
            if displayed.eq_ignore_ascii_case(key) {
                return vk;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains_includes_exclusive_edges() {
        // `IsPointWihtinRect`/`RecordForm` both use `<= Right/Bottom`
        // against exclusive-edge bounds — the one-past-edge pixel is
        // inside. Pins the quirk against a well-meaning `<` "fix".
        let r = Rect::new(10, 20, 30, 40); // pixels x:10..29, y:20..39
        assert!(r.contains(10, 20));
        assert!(r.contains(30, 40)); // one past the last pixel — inside
        assert!(!r.contains(31, 20));
        assert!(!r.contains(10, 41));
        assert!(!r.contains(9, 20));
    }

    #[test]
    fn culture_search_semantics_ignorable_kelvin_overlap() {
        // Pins the exact match semantics any search implementation
        // must keep: ignorables skipped on both sides, U+212A == 'K',
        // UTF-16 offset of the first significant matched char, and
        // overlapping/partial-prefix matches found at the earliest
        // position.
        assert_eq!(culture_index_of("\u{AD}ab\u{AD}c", "abc"), Some(1));
        assert_eq!(culture_index_of("abc", "a\u{AD}bc"), Some(0));
        assert_eq!(culture_index_of("x\u{212A}ey", "Key"), Some(1));
        assert_eq!(culture_index_of("xKey", "\u{212A}ey"), Some(1));
        assert_eq!(culture_index_of("aaaa", "aaa"), Some(0));
        assert_eq!(culture_index_of("aaab", "aab"), Some(1));
        assert_eq!(culture_index_of("ababababc", "ababc"), Some(4));
        assert_eq!(culture_index_of("abc", ""), Some(0));
        assert_eq!(culture_index_of("abc", "\u{AD}"), Some(0));
        assert_eq!(culture_index_of("", "a"), None);
        assert_eq!(culture_index_of("ab", "abc"), None);
        assert!(culture_starts_with("\u{AD}Key", "\u{212A}ey"));
        assert!(!culture_starts_with("Key", "Keys"));
        assert!(culture_starts_with("anything", ""));
        assert!(culture_ends_with("file.mcr\u{AD}", ".mcr"));
        assert!(!culture_ends_with("file.mcr", "x.mcr"));
        assert!(culture_ends_with("anything", ""));
    }

    #[test]
    fn culture_index_of_repetitive_haystack_is_not_quadratic() {
        // IF CLIPBOARD Contains searches clipboard text (capped at
        // 32 MiB) for user text: a repetitive haystack with a long
        // near-matching needle must not degrade to O(n*m) — at this
        // size the naive scan needs billions of comparisons and the
        // playback thread hangs for seconds to minutes.
        let haystack = "a".repeat(2_000_000);
        let needle = format!("{}b", "a".repeat(2_000));
        let start = std::time::Instant::now();
        assert_eq!(culture_index_of(&haystack, &needle), None);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "culture_index_of took {:?} on a repetitive haystack",
            start.elapsed()
        );
        // A match at the very end is still found at its exact offset.
        let haystack = format!("{}b", "a".repeat(100_000));
        let needle = format!("{}b", "a".repeat(2_000));
        assert_eq!(culture_index_of(&haystack, &needle), Some(98_000));
    }

    #[test]
    fn keys_enum_name_matches_enum_getname() {
        // .NET Framework 4.x `Enum.GetName(typeof(Keys), vk)` names —
        // verified by csc probe. Includes real quirks: the `IMEAceept`
        // misspelling, `Oem*` casing, and IME keys at 21-31.
        assert_eq!(keys_enum_name(21), Some("KanaMode"));
        assert_eq!(keys_enum_name(23), Some("JunjaMode"));
        assert_eq!(keys_enum_name(24), Some("FinalMode"));
        assert_eq!(keys_enum_name(25), Some("HanjaMode"));
        assert_eq!(keys_enum_name(28), Some("IMEConvert"));
        assert_eq!(keys_enum_name(29), Some("IMENonconvert"));
        assert_eq!(keys_enum_name(30), Some("IMEAceept"));
        assert_eq!(keys_enum_name(31), Some("IMEModeChange"));
        assert_eq!(keys_enum_name(33), Some("PageUp"));
        assert_eq!(keys_enum_name(44), Some("PrintScreen"));
        assert_eq!(keys_enum_name(187), Some("Oemplus"));
        assert_eq!(keys_enum_name(188), Some("Oemcomma"));
        assert_eq!(keys_enum_name(191), Some("OemQuestion"));
        assert_eq!(keys_enum_name(192), Some("Oemtilde"));
        assert_eq!(keys_enum_name(219), Some("OemOpenBrackets"));
        assert_eq!(keys_enum_name(223), Some("Oem8"));
        assert_eq!(keys_enum_name(226), Some("OemBackslash"));
        assert_eq!(keys_enum_name(229), Some("ProcessKey"));
        assert_eq!(keys_enum_name(252), Some("NoName"));
        assert_eq!(keys_enum_name(253), Some("Pa1"));
        assert_eq!(keys_enum_name(254), Some("OemClear"));
        assert_eq!(keys_enum_name(0xFFFF), None);
    }

    #[test]
    fn mouse_event_name_rejects_hex_discriminants() {
        // .NET `Enum.Parse` numeric path is decimal-only (`Convert.
        // ChangeType` -> `int.Parse`): `0x` literals fail the numeric
        // parse, miss the name lookup, and hit the ArgumentException ->
        // LeftButtonDown fallback.
        assert_eq!(
            MouseEventCodes::from_event_name("0x204").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
        assert_eq!(
            MouseEventCodes::from_event_name("0X202").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
        assert_eq!(
            MouseEventCodes::from_event_name("-0x1").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
        assert_eq!(
            MouseEventCodes::from_event_name("0x").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
        // Decimal discriminants still work, sign included.
        assert_eq!(
            MouseEventCodes::from_event_name("516").unwrap(),
            MouseEventCodes::RightButtonDown
        );
        assert_eq!(
            MouseEventCodes::from_event_name("-1").unwrap(),
            MouseEventCodes::Click
        );
    }

    #[test]
    fn mouse_event_name_rejects_i64_overflow_numerics() {
        // .NET `int.Parse` inside `Enum.Parse` throws OverflowException
        // for out-of-range numerics — including values past i64, which
        // Rust's `parse::<i64>` rejects. Those must be a parse `Err`,
        // not the `LeftButtonDown` name-lookup fallback.
        for name in [
            "99999999999999999999999",
            "-99999999999999999999999",
            "+9223372036854775808",
        ] {
            assert!(
                MouseEventCodes::from_event_name(name).is_err(),
                "{name} should be an overflow error"
            );
        }
        // i64-parseable but out-of-i32-range already errored; the name
        // lookup still applies to non-numeric text.
        assert_eq!(
            MouseEventCodes::from_event_name("not_a_number").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
    }

    #[test]
    fn mouse_event_name_comma_list_or_semantics() {
        // .NET `Enum.Parse` ORs comma-separated discriminants for any
        // enum: "Click, Move" -> -1|512 = -1 -> Click;
        // "Move, Wheel" -> 512|522 = 522 -> Wheel;
        // "513, 514" -> 515 -> Other(515).
        assert_eq!(
            MouseEventCodes::from_event_name("Click, Move").unwrap(),
            MouseEventCodes::Click
        );
        assert_eq!(
            MouseEventCodes::from_event_name("Move, Wheel").unwrap(),
            MouseEventCodes::Wheel
        );
        assert_eq!(
            MouseEventCodes::from_event_name("513, 514").unwrap(),
            MouseEventCodes::Other(515)
        );
        // An unknown element -> ArgumentException -> LeftButtonDown.
        assert_eq!(
            MouseEventCodes::from_event_name("Click, Bogus").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
        // i64-overflow element still propagates OverflowException.
        assert!(MouseEventCodes::from_event_name("Click, 99999999999999999999999").is_err());
    }

    #[test]
    fn mouse_event_name_tolerates_case_variants() {
        // Hand-authored lines: a lowercase/padded event field must not
        // silently become LeftButtonDown (a button press with no
        // release) — the same tolerance the keyboard event parser
        // already applies so `keydown` does not become KeyUp.
        for (name, expected) in [
            ("move", MouseEventCodes::Move),
            ("MOVE", MouseEventCodes::Move),
            (" wheel ", MouseEventCodes::Wheel),
            ("horizontalwheel", MouseEventCodes::HorizontalWheel),
            ("click", MouseEventCodes::Click),
            ("Rightclick", MouseEventCodes::RightClick),
            ("leftbuttonup", MouseEventCodes::LeftButtonUp),
            ("RIGHTBUTTONDOWN", MouseEventCodes::RightButtonDown),
            ("middlebuttonup", MouseEventCodes::MiddleButtonUp),
        ] {
            assert_eq!(
                MouseEventCodes::from_event_name(name).unwrap(),
                expected,
                "{name:?}"
            );
        }
        // Comma-list elements get the same tolerance.
        assert_eq!(
            MouseEventCodes::from_event_name("move, wheel").unwrap(),
            MouseEventCodes::Wheel
        );
        // Genuinely unknown names keep the LeftButtonDown catch arm.
        assert_eq!(
            MouseEventCodes::from_event_name("clik").unwrap(),
            MouseEventCodes::LeftButtonDown
        );
    }

    // ---- keys_enum_name / keys_representation (Hotkey.GetStringRepresentation)
    // ---- Reference: `Enum.GetName(typeof(Keys), vk)` + `Substring(1)` iff
    // `(uint)(vk - 48) <= 9` (IL `bgt.un`, verified in all 3 binaries —
    // analysis/il-verification-w3.md §1 + addendum). Member names below are
    // the .NET Framework `System.Windows.Forms.Keys` spellings, including
    // the real `IMEAceept` misspelling and `Oem*` casing.

    #[test]
    fn keys_enum_name_contiguous_ranges_are_exhaustive() {
        // Every vk in a contiguous Keys range must return its member name —
        // catches a dropped/renamed entry in the table.
        for vk in 48..=57 {
            assert_eq!(
                keys_enum_name(vk).unwrap(),
                format!("D{}", vk - 48),
                "vk {vk}"
            );
        }
        for vk in 65..=90 {
            let expected = char::from_u32(vk as u32).unwrap().to_string();
            assert_eq!(keys_enum_name(vk).unwrap(), expected, "vk {vk}");
        }
        for vk in 96..=105 {
            assert_eq!(
                keys_enum_name(vk).unwrap(),
                format!("NumPad{}", vk - 96),
                "vk {vk}"
            );
        }
        for vk in 112..=135 {
            assert_eq!(
                keys_enum_name(vk).unwrap(),
                format!("F{}", vk - 111),
                "vk {vk}"
            );
        }
    }

    #[test]
    fn keys_enum_name_gaps_and_out_of_range_return_none() {
        // vks with NO `Keys` member -> `Enum.GetName` returns null -> None.
        // Includes the gaps between every contiguous block plus
        // negative/out-of-range values.
        for vk in [
            -1, -48, 7, 11, 14, 15, 22, 26, 58, 59, 60, 61, 62, 63, 64, 94, 136, 137, 138, 139,
            140, 141, 142, 143, 146, 147, 148, 159, 185, 194, 195, 200, 210, 218, 224, 225, 227,
            228, 230, 232, 240, 245, 255, 256, 1000, 65535,
        ] {
            assert_eq!(keys_enum_name(vk), None, "vk {vk}");
        }
    }

    #[test]
    fn keys_representation_digit_strip_uses_unsigned_bound() {
        // The IL is `bgt.un`: Substring(1) fires iff (uint)(vk-48) <= 9,
        // i.e. vk in 48..=57 (D0..D9 -> "0".."9"). The reference signed
        // `(int)keyCode - 48 <= 9` is an ILSpy artifact that would strip
        // EVERY vk <= 57 — this table pins the real bound.
        for vk in 48..=57 {
            assert_eq!(
                keys_representation(vk, HotkeyModifiers::NONE),
                char::from(b'0' + (vk - 48) as u8).to_string(),
                "vk {vk}"
            );
        }
        // Boundary keys BELOW 48 keep their FULL enum name — the signed
        // bug would render "ack"/"enu"/"ageUp"/"ab"/"eturn"/"MEAceept".
        assert_eq!(keys_representation(8, HotkeyModifiers::NONE), "Back");
        assert_eq!(keys_representation(9, HotkeyModifiers::NONE), "Tab");
        assert_eq!(keys_representation(13, HotkeyModifiers::NONE), "Return");
        assert_eq!(keys_representation(18, HotkeyModifiers::NONE), "Menu");
        assert_eq!(keys_representation(30, HotkeyModifiers::NONE), "IMEAceept");
        assert_eq!(keys_representation(32, HotkeyModifiers::NONE), "Space");
        assert_eq!(keys_representation(33, HotkeyModifiers::NONE), "PageUp");
        assert_eq!(keys_representation(34, HotkeyModifiers::NONE), "Next");
        assert_eq!(keys_representation(47, HotkeyModifiers::NONE), "Help");
        // vk == 0 is Keys.None -> "None" (NO "(none)" shortcut here — that
        // lives in Hotkey.ToString/hotkey_string only).
        assert_eq!(keys_representation(0, HotkeyModifiers::NONE), "None");
        // Above 57: no strip — NumPad0/F1/LWin/OemBackslash render whole.
        assert_eq!(keys_representation(58, HotkeyModifiers::NONE), "");
        assert_eq!(keys_representation(64, HotkeyModifiers::NONE), "");
        assert_eq!(keys_representation(65, HotkeyModifiers::NONE), "A");
        assert_eq!(keys_representation(91, HotkeyModifiers::NONE), "LWin");
        assert_eq!(keys_representation(96, HotkeyModifiers::NONE), "NumPad0");
        assert_eq!(keys_representation(112, HotkeyModifiers::NONE), "F1");
        assert_eq!(
            keys_representation(226, HotkeyModifiers::NONE),
            "OemBackslash"
        );
        // Negative / unmapped vk: Enum.GetName -> null -> "" (+ mods only).
        assert_eq!(keys_representation(-1, HotkeyModifiers::NONE), "");
        assert_eq!(keys_representation(-48, HotkeyModifiers::NONE), "");
        assert_eq!(keys_representation(0xFFFF, HotkeyModifiers::NONE), "");
    }

    #[test]
    fn keys_representation_modifier_prefix_order_is_fixed() {
        // C# appends Shift+, Ctrl+, Alt+, Windows+ in THAT order regardless
        // of flag combination order (bits, so order can't vary anyway —
        // the pin guards a future reorder).
        let all = HotkeyModifiers::SHIFT
            | HotkeyModifiers::CONTROL
            | HotkeyModifiers::ALT
            | HotkeyModifiers::WIN;
        assert_eq!(keys_representation(80, all), "Shift+Ctrl+Alt+Windows+P");
        assert_eq!(keys_representation(88, HotkeyModifiers::WIN), "Windows+X");
        assert_eq!(
            keys_representation(123, HotkeyModifiers::WIN),
            "Windows+F12"
        );
        assert_eq!(
            keys_representation(91, HotkeyModifiers::WIN),
            "Windows+LWin"
        );
        assert_eq!(
            keys_representation(92, HotkeyModifiers::WIN),
            "Windows+RWin"
        );
        assert_eq!(
            keys_representation(88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL),
            "Ctrl+Alt+X"
        );
        assert_eq!(
            keys_representation(49, HotkeyModifiers::CONTROL | HotkeyModifiers::SHIFT),
            "Shift+Ctrl+1"
        );
        // Unmapped vk still emits the modifier prefixes (GetName null -> "").
        assert_eq!(keys_representation(300, HotkeyModifiers::CONTROL), "Ctrl+");
        // Out-of-range modifier bits (the .mcr parser stores the raw int)
        // still drive HasFlag semantics on the defined flags: 271 =
        // Shift|Ctrl|Alt|Win|0x100.
        assert_eq!(
            keys_representation(81, HotkeyModifiers(271)),
            "Shift+Ctrl+Alt+Windows+Q"
        );
    }

    #[test]
    fn vk_by_key_name_accepts_displayed_aliases_case_and_padding() {
        // Every name the hotkey surfaces display must parse back to
        // its VK: copying `PageUp`/`LWin`/`LShiftKey` (etc.) into a
        // hand-authored Keyboard line, the edit dialog or
        // `--abortkey` used to degrade silently to key 0 ("none")
        // and re-save with the intent destroyed.
        for vk in 0..=255 {
            if let Some(name) = keys_enum_name(vk) {
                assert_eq!(vk_by_key_name(name), vk, "displayed name {name}");
            }
            let canonical = key_name_by_vk(vk);
            if !canonical.starts_with("KeyCode") {
                assert_eq!(vk_by_key_name(&canonical), vk, "canonical {canonical}");
            }
            // The read-only hotkey display strips the `D` from
            // D0–D9, showing the bare digit; that spelling must
            // parse back too (`Keyboard : 5 : …` was key 0).
            let displayed = keys_representation(vk, HotkeyModifiers::NONE);
            if !displayed.is_empty() {
                assert_eq!(vk_by_key_name(&displayed), vk, "displayed {displayed}");
            }
        }
        assert_eq!(vk_by_key_name("0"), 48);
        assert_eq!(vk_by_key_name(" 5 "), 53);
        assert_eq!(vk_by_key_name("9"), 57);
        // Spot-check the spellings that differ between the tables.
        assert_eq!(vk_by_key_name("PageUp"), 33);
        assert_eq!(vk_by_key_name("PageDown"), 34);
        assert_eq!(vk_by_key_name("LWin"), 91);
        assert_eq!(vk_by_key_name("RWin"), 92);
        assert_eq!(vk_by_key_name("LShiftKey"), 160);
        assert_eq!(vk_by_key_name("RControlKey"), 163);
        assert_eq!(vk_by_key_name("LMenu"), 164);
        assert_eq!(vk_by_key_name("ShiftKey"), 16);
        assert_eq!(vk_by_key_name("ControlKey"), 17);
        assert_eq!(vk_by_key_name("Oem1"), 186);
        assert_eq!(vk_by_key_name("VolumeUp"), 175);
        // Canonical spellings keep their exact VKs (Print !=
        // PrintScreen, Menu is the generic Alt).
        assert_eq!(vk_by_key_name("Print"), 42);
        assert_eq!(vk_by_key_name("PrintScreen"), 44);
        assert_eq!(vk_by_key_name("Menu"), 18);
        // Padding and ASCII case variants of known names resolve,
        // and so does the KeyCode escape in any case; unknown
        // names do not.
        assert_eq!(vk_by_key_name(" enter "), 13);
        assert_eq!(vk_by_key_name("f5"), 116);
        assert_eq!(vk_by_key_name("a"), 65);
        assert_eq!(vk_by_key_name("prior"), 33);
        assert_eq!(vk_by_key_name("Bogus"), 0);
        assert_eq!(vk_by_key_name(""), 0);
        assert_eq!(vk_by_key_name("keycode5"), 5);
        assert_eq!(vk_by_key_name("KEYCODE5"), 5);
        assert_eq!(vk_by_key_name(" KeyCode5"), 5);
        assert_eq!(vk_by_key_name("KeyCode5"), 5);
    }

    #[test]
    fn vk_by_key_name_accepts_menu_capture_and_common_aliases() {
        // Spellings neither name table carries: menu labels
        // (`PgUp`/`PgDn`/`Ins`/`Del`), hotkey-capture names
        // (`Backspace`/`CapsLock`/`ScrollLock`) and common spellings
        // (`Esc`, `Spacebar`, bare modifiers). `.mcr` Keyboard lines
        // already accepted these; the edit dialog and
        // `--abortkey`/`--pausekey` go through this lookup and used
        // to reject them (key 0) for the same typed name.
        for (name, vk, canonical) in [
            ("PgUp", 33, "PageUP"),
            ("PgDn", 34, "PageDOWN"),
            ("Ins", 45, "Insert"),
            ("Del", 46, "Delete"),
            ("Backspace", 8, "Back"),
            ("CapsLock", 20, "Capital"),
            ("ScrollLock", 145, "Scroll"),
            ("Esc", 27, "Escape"),
            ("Spacebar", 32, "Space"),
            ("Shift", 16, "KeyCode16"),
            ("Control", 17, "KeyCode17"),
            ("Ctrl", 17, "KeyCode17"),
            ("Alt", 18, "Menu"),
        ] {
            assert_eq!(vk_by_key_name(name), vk, "{name}");
            // Case and padding are tolerated, as with table names.
            assert_eq!(
                vk_by_key_name(&format!(" {} ", name.to_ascii_uppercase())),
                vk,
                "padded/upper {name}"
            );
            // Accepting an alias must not move the canonical
            // save/display spelling, and the canonical spelling is
            // a fixed point of the lookup.
            assert_eq!(key_name_by_vk(vk), canonical, "canonical for {name}");
            assert_eq!(vk_by_key_name(canonical), vk, "canonical {canonical}");
        }
        // Genuinely unknown names still return 0 (`none` is the
        // stored spelling of key 0 on purpose).
        assert_eq!(vk_by_key_name("ZZZ_UNKNOWN_KEY"), 0);
        assert_eq!(vk_by_key_name("none"), 0);
    }

    #[test]
    fn vk_by_key_name_accepts_spaced_key_names() {
        // The multi-word key names are written spaced everywhere
        // outside the stored tables — keycaps and OS dialogs say
        // `Page Up`, `Print Screen`, `Caps Lock`, `Num Lock` —
        // so a hand-authored Keyboard/WAIT FOR USER line, a
        // settings `*Key` name or `--abortkey "Page Up"` naming
        // one degraded to key 0 / the field default / a load
        // error, while the squashed table spelling (`PageUp`)
        // loaded. Word separators (space, underscore, hyphen,
        // repeats) between the words of a known name denote the
        // same key; unknown spaced names still return 0, and a
        // lone separator keeps its glyph/unknown reading.
        for (name, vk) in [
            ("Page Up", 33),
            ("Page Down", 34),
            ("Print Screen", 44),
            ("Caps Lock", 20),
            ("Num Lock", 144),
            ("Scroll Lock", 145),
            ("Back Space", 8),
            ("page-up", 33),
            ("PAGE_DOWN", 34),
            ("Print  Screen", 44),
            (" Caps\tLock ", 20),
            ("Space Bar", 32),
        ] {
            assert_eq!(vk_by_key_name(name), vk, "{name:?}");
        }
        assert_eq!(vk_by_key_name("Page Sideways"), 0);
        assert_eq!(vk_by_key_name("Banana Split"), 0);
        assert_eq!(vk_by_key_name("-"), 189);
        assert_eq!(vk_by_key_name("_"), 0);
        assert_eq!(vk_by_key_name(" - "), 189);
    }

    #[test]
    fn vk_by_key_name_accepts_punctuation_glyphs() {
        // A lone letter and a lone digit already name their keys
        // (`a`, `5`), but the punctuation keys had no glyph
        // spelling: `Keyboard : ; : KeyPress` (or typing `;` into
        // the edit dialog / `--abortkey ';'`) degraded silently to
        // key 0 ("none") and re-saved with the intent destroyed,
        // even though the recorded form of the same key is the
        // opaque `KeyCode186`. The unshifted glyph on a US layout
        // names its OEM key, like the bare digit names the D row;
        // shifted glyphs (`:`, `?`, `+`, …) are chords, not keys,
        // and stay unknown.
        for (glyph, vk) in [
            (";", 186),
            ("=", 187),
            (",", 188),
            ("-", 189),
            (".", 190),
            ("/", 191),
            ("`", 192),
            ("[", 219),
            ("\\", 220),
            ("]", 221),
            ("'", 222),
        ] {
            assert_eq!(vk_by_key_name(glyph), vk, "glyph {glyph:?}");
            assert_eq!(
                vk_by_key_name(&format!(" {glyph} ")),
                vk,
                "padded glyph {glyph:?}"
            );
            // Saving keeps the canonical spelling, a fixed point.
            assert_eq!(key_name_by_vk(vk), format!("KeyCode{vk}"));
            assert_eq!(vk_by_key_name(&key_name_by_vk(vk)), vk);
        }
        for shifted in [
            ":", "?", "+", "*", "_", "|", "~", "{", "}", "<", ">", "\"", "!",
        ] {
            assert_eq!(vk_by_key_name(shifted), 0, "shifted glyph {shifted:?}");
        }
    }

    #[test]
    fn unbound_key_name_recognition_is_case_insensitive() {
        // VK 0 displays as "none" in the Keyboard table and "None"
        // on the hotkey surfaces, and every other key name matches
        // case-insensitively, so the explicit-unbind spelling must
        // too — callers use this to accept it while still rejecting
        // unknown names, which also resolve to 0.
        for name in ["none", "None", "NONE", "nOnE", " None ", "\u{A0}NONE\u{A0}"] {
            assert!(is_unbound_key_name(name), "{name:?}");
            assert_eq!(vk_by_key_name(name), 0, "{name:?}");
        }
        for name in ["", "  ", "non", "nonee", "no\u{AD}ne", "KeyCode0", "Enter"] {
            assert!(!is_unbound_key_name(name), "{name:?}");
        }
    }

    #[test]
    fn keycode_escape_recognition_matches_lookup_for_invisible_chars() {
        // The `KeyCode` contains-check is culture-sensitive, but the
        // tail is a blind 7-UTF-16-unit slice: a collation-ignorable
        // inserted anywhere in the prefix (or between prefix and
        // digits, or after them) leaves a non-numeric tail, so the
        // spelling is unknown — exactly like an ignorable inside an
        // ordinary name, which no entry point matches either. The
        // strict `.mcr` path errors on the same spellings; accepting
        // only the zero tail here would make `Key\u{AD}Code0` valid
        // while `Key\u{AD}Code5` stays invalid.
        for name in [
            "Key\u{AD}Code0",
            "Key\u{200B}Code0",
            "\u{AD}KeyCode0",
            "KeyCode\u{AD}0",
            "KeyCode0\u{AD}",
            "Key\u{AD}Code5",
            "Ent\u{AD}er",
            "\u{AD}Enter",
            "Enter\u{AD}",
            "no\u{AD}ne",
            // NBSP is not collation-ignorable: inside the name it
            // breaks the match just like any other character.
            "Key\u{A0}Code0",
        ] {
            assert_eq!(vk_by_key_name(name), 0, "{name:?} must stay unknown");
            let tail = keycode_escape_tail(name);
            assert!(
                tail.as_deref()
                    .is_none_or(|t| t.trim().parse::<i32>().is_err()),
                "{name:?} tail {tail:?} must not parse as a VK"
            );
        }
        // The Kelvin sign is the one prefix variant that stays
        // aligned with the 7-unit slice, so it is recognised for
        // every tail — including 0, which callers distinguish from
        // an unknown name through the tail, not a verbatim prefix.
        assert_eq!(vk_by_key_name("\u{212A}eyCode5"), 5);
        assert_eq!(vk_by_key_name("\u{212A}eyCode0"), 0);
        assert_eq!(
            keycode_escape_tail("\u{212A}eyCode0").as_deref(),
            Some("0")
        );
        assert_eq!(keycode_escape_tail("KeyCode0").as_deref(), Some("0"));
        assert_eq!(keycode_escape_tail("Enter"), None);
        // NBSP padding is ordinary whitespace padding: the lookup
        // trims it for names, and the CLI/dialog trim before their
        // `KeyCode0` recognition, so padded spellings stay valid
        // there even though the untrimmed escape tail misaligns.
        assert_eq!(vk_by_key_name("\u{A0}Enter\u{A0}"), 13);
    }

    #[test]
    fn keyboard_event_name_tolerates_case_and_padding() {
        // A padded/lowercase event field must not silently become
        // KeyUp (a press turning into a release); unknown names
        // keep the historical KeyUp catch arm.
        assert_eq!(
            KeyboardEventType::from_event_name(" keydown "),
            KeyboardEventType::KeyDown
        );
        assert_eq!(
            KeyboardEventType::from_event_name("KEYPRESS"),
            KeyboardEventType::KeyPress
        );
        assert_eq!(
            KeyboardEventType::from_event_name("systemkeydown"),
            KeyboardEventType::KeyDown
        );
        assert_eq!(
            KeyboardEventType::from_event_name("KeyUp"),
            KeyboardEventType::KeyUp
        );
        assert_eq!(
            KeyboardEventType::from_event_name("Bogus"),
            KeyboardEventType::KeyUp
        );
    }

    #[test]
    fn canonical_hotkey_vk_collapses_alias_spellings_only() {
        // Generic modifier / Print spellings canonicalize to the
        // left-hand / Snapshot spelling the backends grab.
        assert_eq!(canonical_hotkey_vk(0x10), 0xA0);
        assert_eq!(canonical_hotkey_vk(0x11), 0xA2);
        assert_eq!(canonical_hotkey_vk(0x12), 0xA4);
        assert_eq!(canonical_hotkey_vk(0x2A), 0x2C);
        // Canonical spellings and right-hand variants are fixed
        // points — right-hand keys are distinct physical keys.
        for vk in [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x2C, 0x51, 0] {
            assert_eq!(canonical_hotkey_vk(vk), vk);
        }
    }

    #[test]
    fn hotkey_chords_collide_on_effective_chord_only() {
        use HotkeyModifiers as M;
        // Alias VK spelling + stray modifier bits: one chord.
        assert!(hotkey_chords_collide(0x10, M(0x4000 | 2), 0xA0, M::CONTROL));
        assert!(hotkey_chords_collide(0x2A, M::NONE, 0x2C, M(-16)));
        // Right-hand variant and a different mask stay distinct.
        assert!(!hotkey_chords_collide(0x10, M::CONTROL, 0xA1, M::CONTROL));
        assert!(!hotkey_chords_collide(0x51, M::CONTROL, 0x51, M::ALT));
        // Unbound/corrupt VKs arm nothing and collide with nothing.
        assert!(!hotkey_chords_collide(0, M::CONTROL, 0, M::CONTROL));
        assert!(!hotkey_chords_collide(-1, M::CONTROL, -1, M::CONTROL));
        assert!(!hotkey_chords_collide(999, M::CONTROL, 999, M::CONTROL));
        assert!(!hotkey_chords_collide(256, M::CONTROL, 0x51, M::CONTROL));
        // Byte-range edges stay armable.
        assert!(is_armable_hotkey_vk(1));
        assert!(is_armable_hotkey_vk(255));
        assert!(!is_armable_hotkey_vk(0));
        assert!(!is_armable_hotkey_vk(-1));
        assert!(!is_armable_hotkey_vk(256));
        // LWin/RWin are modifiers, never a chord key; their
        // neighbours Apps/Pause stay armable.
        assert!(!is_armable_hotkey_vk(91));
        assert!(!is_armable_hotkey_vk(92));
        assert!(is_armable_hotkey_vk(93));
        assert!(is_armable_hotkey_vk(19));
        assert!(!hotkey_chords_collide(91, M::CONTROL, 91, M::CONTROL));
        assert!(!hotkey_chords_collide(92, M::NONE, 92, M::NONE));
        assert_eq!(
            effective_hotkey_chord(0x11, M(0x4000 | 2)),
            (0xA2, M::CONTROL)
        );
    }

    #[test]
    fn hotkey_modifiers_canonical_masks_stray_bits_only() {
        use HotkeyModifiers as M;
        for v in 0..=15 {
            assert_eq!(M(v).canonical(), M(v));
        }
        // Stray high bits, the Win32 MOD_NOREPEAT bit, and
        // negative hand-edited values collapse to the defined
        // flags they carry.
        assert_eq!(M(271).canonical(), M(15));
        assert_eq!(M(0x4000 | 2).canonical(), M::CONTROL);
        assert_eq!(M(-14).canonical(), M::CONTROL);
        assert_eq!(M(-16).canonical(), M::NONE);
    }
}
