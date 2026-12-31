//! Pure helpers for the Windows backend (`backends/windows`).
//!
//! Everything here is platform-independent arithmetic/string logic so it can
//! be unit-tested on any host; the `windows` crate calls live in
//! `backends/windows/` behind `#[cfg(windows)]`.

use regex::Regex;

use crate::command::{fold_case_simple, like, window_caption_is_blank};
use crate::primitives::{canonical_hotkey_vk, HotkeyModifiers, KeyboardEventType, MouseEventCodes};

// ---- Win32 constant values (kept as plain ints so this file needs no
// `windows` crate on non-Windows targets) ----

pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;

pub const KEYBD_EVENT_FLAG_EXTENDED: u32 = 0x0001;
pub const KEYBD_EVENT_FLAG_KEYUP: u32 = 0x0002;
pub const KEYBD_EVENT_FLAG_UNICODE: u32 = 0x0004;

/// KBDLLHOOKSTRUCT.flags bits.
pub const LLKHF_UP: u32 = 0x80;
#[allow(dead_code)]
pub const LLKHF_INJECTED: u32 = 0x10;

/// RegisterHotKey ids must fit in 0x0000..=0xBFFF.
pub const HOTKEY_ID_MAX: i32 = 0xBFFF;

/// `mouse_event` dwFlags for a `MouseEventCodes` playback event. Mirrors
/// `WindowsBackend.SendMouseButton`; `Move`/`Click`/`RightClick` return
/// `None` (the specified `default: return`).
pub fn mouse_button_dword_flags(code: MouseEventCodes) -> Option<u32> {
    match code {
        MouseEventCodes::LeftButtonDown => Some(MOUSEEVENTF_LEFTDOWN),
        MouseEventCodes::LeftButtonUp => Some(MOUSEEVENTF_LEFTUP),
        MouseEventCodes::RightButtonDown => Some(MOUSEEVENTF_RIGHTDOWN),
        MouseEventCodes::RightButtonUp => Some(MOUSEEVENTF_RIGHTUP),
        MouseEventCodes::MiddleButtonDown => Some(MOUSEEVENTF_MIDDLEDOWN),
        MouseEventCodes::MiddleButtonUp => Some(MOUSEEVENTF_MIDDLEUP),
        MouseEventCodes::Wheel => Some(MOUSEEVENTF_WHEEL),
        MouseEventCodes::HorizontalWheel => Some(MOUSEEVENTF_HWHEEL),
        _ => None,
    }
}

/// Port of the `SendKey` quirk: VK_SHIFT(16)/VK_LSHIFT(160) are sent as
/// VK_RSHIFT(161).
pub fn keyboard_send_vk(vk: i32) -> i32 {
    if vk == 16 || vk == 160 {
        161
    } else {
        vk
    }
}

/// `KEYEVENTF_EXTENDEDKEY` is set for VKs 33-46, 91-93, 96-105
/// (WindowsBackend.SendKey).
pub fn is_extended_vk(vk: i32) -> bool {
    (33..=46).contains(&vk) || (91..=93).contains(&vk) || (96..=105).contains(&vk)
}

/// `dwFlags` for one injected key event (before OR-ing in UNICODE).
pub fn keyboard_event_flags(vk: i32, key_up: bool) -> u32 {
    let mut flags = if is_extended_vk(vk) {
        KEYBD_EVENT_FLAG_EXTENDED
    } else {
        0
    };
    if key_up {
        flags |= KEYBD_EVENT_FLAG_KEYUP;
    }
    flags
}

/// `dwFlags` for one `keybd_event`-style injected key event — the
/// `MacroCommand.SendControlV` path. Unlike [`keyboard_event_flags`]
/// this FORCES `KEYEVENTF_EXTENDEDKEY` on every VK (the specified behaviour passes
/// flags `1`/`3` unconditionally, so even 'V' goes out extended) and is
/// always paired with `wScan = 0` (`bScan = 0`).
pub fn keybd_event_flags(key_up: bool) -> u32 {
    let mut flags = KEYBD_EVENT_FLAG_EXTENDED;
    if key_up {
        flags |= KEYBD_EVENT_FLAG_KEYUP;
    }
    flags
}

/// Normalize a pixel coordinate into SendInput absolute space (0..=65535)
/// over a rect with the given `origin`/`extent`. A degenerate
/// `extent <= 0` yields 0; positions outside the rect clamp to its
/// nearest edge pixel.
///
/// Windows converts the absolute coordinate back to a pixel as
/// `extent * abs / 65536` (integer division — the normalized space
/// spans 0..=65536 over the full extent, not 0..=65535 over
/// `extent - 1`). The textbook `rel * 65535 / (extent - 1)`
/// truncation therefore lands one pixel short for many positions
/// (x=1 on a 1920-wide screen normalized to 34, which maps back
/// to x=0), so a recorded click replayed beside its recorded
/// point. `ceil(rel * 65536 / extent)` is the smallest normalized
/// value that maps back to exactly `rel` for every pixel of any
/// extent up to 65536; past that the normalized space is coarser
/// than the pixel grid and the clamp keeps the value in range.
pub fn abs_coord_65535(pos: i32, origin: i32, extent: i32) -> u32 {
    if extent <= 0 {
        return 0;
    }
    let extent = i64::from(extent);
    let rel = (i64::from(pos) - i64::from(origin)).clamp(0, extent - 1);
    let v = (rel * 65536 + extent - 1) / extent;
    v.min(65535) as u32
}

/// `RegisterHotKey` fsModifiers: HotkeyModifiers bits already equal the
/// MOD_ALT/MOD_CONTROL/MOD_SHIFT/MOD_WIN values (1/2/4/8). Mask to
/// those four: stray stored bits (hand-edited macro/settings values,
/// negatives) are not valid fsModifiers and would make registration
/// fail outright, and a stored MOD_NOREPEAT bit (0x4000) must not
/// silently change the chord's repeat behaviour or make it a
/// different chord from the same flags without it.
pub fn hotkey_fs_modifiers(mods: HotkeyModifiers) -> u32 {
    mods.canonical().0 as u32
}

/// RegisterHotKey id wrap-around for the hotkey pump's shared counter:
/// ids must stay in `0x0000..=0xBFFF`; reaching [`HOTKEY_ID_MAX`] wraps
/// back to 1 (id 0 is never issued). Pure so the wrap is testable
/// off-Windows; consumed by `backends/windows/input.rs`.
pub fn hotkey_next_id(next_id: i32) -> i32 {
    if next_id >= HOTKEY_ID_MAX {
        1
    } else {
        next_id + 1
    }
}

/// `Process.ProcessName` semantics for ENUMERATED names: .NET strips the
/// LAST extension whatever it is (`foo.com` -> `foo`), unlike the
/// query-side `.exe`-only strip in `process_match`. Only used by
/// `process_names()`.
///
/// Mirrors `Path.GetExtension`'s edge rules: a TRAILING dot is not an
/// extension (`"foo."` keeps its dot), and a leading-only dot makes the
/// whole name the extension (`".hidden"` -> `""`).
pub fn strip_process_name_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[..i],
        _ => name,
    }
}

// ---- Clipboard format filter (ClipboardSnapshotAll / ClipboardRestoreAll) ----

/// GDI-handle clipboard formats that cannot round-trip through HGLOBAL
/// memory — skipped by the snapshot. `ClipboardHelper.GetClipboard`
/// enumerates ALL formats, but for these the "data" is a GDI handle, not
/// an HGLOBAL, so its `GlobalSize`/`GlobalLock`/`Marshal.Copy` produces
/// unusable bytes anyway; skipping is the practical equivalent.
/// (`CF_BITMAP`=2, `CF_PALETTE`=9, `CF_ENHMETAFILE`=14).
/// `CF_METAFILEPICT` (3) is NOT skipped: its clipboard payload is an
/// HGLOBAL `METAFILEPICT` struct, which copies/restores cleanly — the
/// reference behaviour round-trips it.
pub const CLIPBOARD_SKIPPED_FORMATS: [u32; 3] = [2, 9, 14];

// ---- Clipboard text-write formats (Clipboard.SetDataObject compatibility) ----

/// Standard clipboard format ids for a plain-text write. The reference's
/// `ClipboardHelper.SetClipboardValue` goes through the desktop UI
/// `Clipboard.SetDataObject(string, ...)` → `OleSetClipboard`, and the
/// OLE clipboard synthesizes the OEM-codepage and locale variants from
/// the text — so a string on the reference's clipboard shows all four of
/// these formats, not just CF_UNICODETEXT/CF_TEXT.
pub const CF_TEXT: u32 = 1;
pub const CF_OEMTEXT: u32 = 7;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_LOCALE: u32 = 16;

/// The formats `clipboard_set_text` publishes, in write order — kept as
/// data (not scattered literals) so the list itself is unit-testable
/// off-Windows.
pub const CLIPBOARD_TEXT_FORMATS: [u32; 4] = [CF_UNICODETEXT, CF_TEXT, CF_OEMTEXT, CF_LOCALE];

/// CF_LOCALE payload — a little-endian DWORD holding the locale /
/// input-language id. The clipboard HGLOBAL is exactly `sizeof(DWORD)`
/// bytes (Wine `dlls/user32/tests/clipboard.c` asserts
/// `GlobalSize == sizeof(UINT)` for synthesized CF_LOCALE).
pub fn clipboard_locale_payload(lcid: u32) -> [u8; 4] {
    lcid.to_le_bytes()
}

/// Whether `format` (a `EnumClipboardFormats` result) is copied into the
/// all-formats clipboard snapshot. Everything except the GDI-handle
/// formats in [`CLIPBOARD_SKIPPED_FORMATS`] is accepted.
pub fn clipboard_format_is_snapshotable(format: u32) -> bool {
    !CLIPBOARD_SKIPPED_FORMATS.contains(&format)
}

/// Whether an all-formats snapshot that copied `retained`
/// formats is only partial: an enumeration/copy failure always
/// is, and so is a clipboard whose every format was skipped
/// (`saw_skipped` with nothing retained) — restoring that
/// empty list would clear real contents (a lone GDI-handle
/// format with no synthesized HGLOBAL counterpart) while
/// passing as a clean empty-clipboard restore. Skipped formats
/// beside retained ones stay quiet: the synthesized
/// counterparts (CF_DIB for CF_BITMAP, CF_METAFILEPICT for
/// CF_ENHMETAFILE) are enumerated and copied, so the contents
/// do come back.
pub fn clipboard_snapshot_is_partial(partial: bool, saw_skipped: bool, retained: usize) -> bool {
    partial || (saw_skipped && retained == 0)
}

/// Running total for the capped all-formats snapshot: adding a
/// format payload of `size` bytes to the `used` bytes already
/// copied stays within `max_bytes`, or `None` when it would pass
/// the cap (checked before the payload is copied, from its
/// HGLOBAL size, so an oversize clipboard is refused without
/// materializing it). Exactly at the cap is allowed.
pub fn clipboard_snapshot_budget_add(used: usize, size: usize, max_bytes: usize) -> Option<usize> {
    let total = used.checked_add(size)?;
    (total <= max_bytes).then_some(total)
}

/// UTF-8 byte length of `units` under lossy conversion (the
/// `String::from_utf16_lossy` the clipboard read applies: a lone
/// surrogate becomes U+FFFD, 3 bytes), or `None` as soon as the
/// running length passes `max_bytes`. Lets the Windows clipboard
/// read reject an oversize CF_UNICODETEXT payload by scanning the
/// already-resident HGLOBAL instead of allocating a String many
/// times the caller's cap first.
pub fn utf16_lossy_utf8_len_capped(units: &[u16], max_bytes: usize) -> Option<usize> {
    let mut total = 0usize;
    let mut i = 0usize;
    while i < units.len() {
        let unit = units[i];
        let bytes = if (0xD800..0xDC00).contains(&unit) {
            // High surrogate: a following low surrogate makes one
            // 4-byte scalar; alone it is a 3-byte replacement.
            if units
                .get(i + 1)
                .is_some_and(|next| (0xDC00..0xE000).contains(next))
            {
                i += 1;
                4
            } else {
                3
            }
        } else if (0xDC00..0xE000).contains(&unit) {
            3 // lone low surrogate -> U+FFFD
        } else if unit < 0x80 {
            1
        } else if unit < 0x800 {
            2
        } else {
            3
        };
        total = total.checked_add(bytes)?;
        if total > max_bytes {
            return None;
        }
        i += 1;
    }
    Some(total)
}

// ---- window state mapping (window.rs) ----

/// `WinApi.GetWindowState` reads `GetWindowPlacement.showCmd` and maps it
/// to the FormWindowState codes the edit dialog uses — 3->Maximized(2),
/// 2->Minimized(1), everything else Normal(0). Verbatim, NOT
/// `IsIconic`/`IsZoomed` (which can disagree with the stored `showCmd`).
/// `showCmd` is `u32` — the `windows` crate types `WINDOWPLACEMENT.
/// showCmd` unsigned (winuser.h declares it `UINT`).
pub fn show_cmd_to_window_state(show_cmd: u32) -> i32 {
    match show_cmd {
        3 => 2, // SW_SHOWMAXIMIZED -> FormWindowState.Maximized
        2 => 1, // SW_SHOWMINIMIZED -> FormWindowState.Minimized
        _ => 0, // everything else -> FormWindowState.Normal
    }
}

// `SW_*` show-command values as plain ints (winuser.h) — kept as ints so
// this file needs no `windows` crate on non-Windows targets.
pub const SW_SHOWNORMAL: i32 = 1;
pub const SW_SHOWMINIMIZED: i32 = 2;
pub const SW_SHOWMAXIMIZED: i32 = 3;

/// `SetWindowRectByTitle`'s state->`ShowWindow` map (window.rs): the
/// specified state codes are 2=Maximized, 1=Minimized, anything else =
/// Normal (SW_SHOWNORMAL).
pub fn window_state_show_cmd(state: i32) -> i32 {
    match state {
        2 => SW_SHOWMAXIMIZED,
        1 => SW_SHOWMINIMIZED,
        _ => SW_SHOWNORMAL,
    }
}

// ---- mod.rs: shutdown / shell / rasdlg decisions ----

/// `EWX_*` ExitWindowsEx flags (winuser.h) as plain ints.
pub const EWX_LOGOFF: u32 = 0x0000_0000;
pub const EWX_SHUTDOWN: u32 = 0x0000_0001;
pub const EWX_REBOOT: u32 = 0x0000_0002;
pub const EWX_FORCE: u32 = 0x0000_0004;

/// `ShutdownCommand.DoExitWin` flag combos: host codes 0=LogOff →
/// EWX_LOGOFF, 2=Reboot → EWX_REBOOT|EWX_FORCE, else ShutDown →
/// EWX_SHUTDOWN|EWX_FORCE — the exact flag combos the specified used.
pub fn shutdown_exit_flags(code: i32) -> u32 {
    match code {
        0 => EWX_LOGOFF,
        2 => EWX_REBOOT | EWX_FORCE,
        _ => EWX_SHUTDOWN | EWX_FORCE,
    }
}

/// `open_file`'s verb decision (mod.rs): `Some("runas")` only for the
/// admin path — the specified leaves `ProcessStartInfo.Verb` EMPTY otherwise so
/// .NET passes `lpVerb = NULL` (the shell's registered default verb, NOT
/// the literal "open"). `open_url` always passes `None` for the same
/// reason.
pub fn open_file_verb(run_as_admin: bool) -> Option<&'static str> {
    if run_as_admin {
        Some("runas")
    } else {
        None
    }
}

/// Interpret `ShellExecuteW`'s return value: `<= 32` is a `SE_ERR_*`
/// failure code (missing file, no association, declined UAC), anything
/// above is the launched instance handle. Shared by the checked
/// `open_url`/`open_file` arms so neither can drift into treating a
/// failure code as success.
pub fn shell_execute_result(rc: isize) -> Result<(), String> {
    if rc <= 32 {
        Err(format!("ShellExecute failed ({rc})"))
    } else {
        Ok(())
    }
}

/// Warning text for a failed playback `OPEN FILE`. Playback swallows
/// the launch failure itself (the command counts as executed), so
/// this message — logged every time and queued once for the GUI —
/// is the only trace that the target never opened; it must name the
/// target, like the Linux/macOS arms' log line.
pub fn open_file_failure_warning(path: &str, error: &str) -> String {
    format!("could not open {path}: {error}")
}

/// Warning text for a refused `ExitWindowsEx` (SHUTDOWN command).
/// Playback carries on after the failure, so this message — queued
/// once for the GUI, since stderr is invisible there — is the only
/// trace that the machine is NOT shutting down / restarting /
/// logging off; it must name which action was refused. Host codes
/// match `shutdown_exit_flags`: 0=LogOff, 2=Reboot, else ShutDown.
pub fn shutdown_failure_warning(code: i32, error: &str) -> String {
    let action = match code {
        0 => "log off",
        2 => "restart",
        _ => "shut down",
    };
    format!("could not {action}: {error} — playback continues")
}

/// Warning text for a refused `LockWorkStation` (SHUTDOWN : Lock).
/// A silently unlocked workstation is a security surprise, so the
/// failure is queued once for the GUI like the shutdown arm.
pub fn lock_failure_warning(error: &str) -> String {
    format!("could not lock the workstation: {error} — playback continues")
}

/// Warning text for a failed CLOSE/SWITCH/MOVE WINDOW operation:
/// the window was found but the OS refused the operation (an
/// elevated target window rejecting `PostMessage`/`SetWindowPos`
/// from a non-elevated macro, or the foreground lock keeping
/// SWITCH from landing). Queued once for the GUI; `detail` carries
/// the OS error or the foreground outcome.
pub fn window_op_failure_warning(op: &str, title: &str, detail: &str) -> String {
    format!("{op} {title:?} failed: {detail}")
}

/// A CLOSE/SWITCH/MOVE WINDOW failure, split by cause so the host
/// warns with the right hint: a refused op (elevated target,
/// foreground lock) vs an `EnumDesktopWindows` failure that meant
/// the caption was never even searched. Collapsing the second into
/// the silent not-found no-op made a broken desktop session look
/// like "window not open"; collapsing it into the first would
/// blame elevation for an enumeration error. A merely not-found
/// title stays a silent no-op on every backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowOpFailure {
    /// The window was found but the OS refused the operation.
    Refused(String),
    /// The desktop windows could not be enumerated, so no window
    /// was searched for at all.
    EnumerationFailed(String),
}

impl WindowOpFailure {
    pub fn message(&self) -> &str {
        match self {
            WindowOpFailure::Refused(msg) | WindowOpFailure::EnumerationFailed(msg) => msg,
        }
    }

    pub fn is_enumeration_failure(&self) -> bool {
        matches!(self, WindowOpFailure::EnumerationFailed(_))
    }
}

/// [`WindowOpFailure::Refused`] from the op/title/detail triple.
pub fn window_op_refused_failure(op: &str, title: &str, detail: &str) -> WindowOpFailure {
    WindowOpFailure::Refused(window_op_failure_warning(op, title, detail))
}

/// [`WindowOpFailure::EnumerationFailed`]: names the op and the
/// caption that was never searched, with the Win32 code.
pub fn window_op_enumeration_failure(op: &str, title: &str, code: u32) -> WindowOpFailure {
    WindowOpFailure::EnumerationFailed(format!(
        "{op} {title:?} could not run: the desktop windows could not be \
         enumerated (EnumDesktopWindows failed with code {code}) — this is \
         not a \"window not found\" result; the command is a no-op until \
         window enumeration works again"
    ))
}

/// [`WindowOpFailure::EnumerationFailed`] for a match collected
/// before `EnumDesktopWindows` failed partway: the op still ran on
/// that match, but enumeration order is last-match-wins, so a
/// later matching window may have been missed and the window acted
/// on may not be the intended one. Acting on it silently hid that.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn window_op_partial_enumeration_failure(op: &str, title: &str, code: u32) -> WindowOpFailure {
    WindowOpFailure::EnumerationFailed(format!(
        "{op} {title:?} ran on a matching window already found, but \
         enumerating the desktop windows failed partway \
         (EnumDesktopWindows failed with code {code}) — a later \
         matching window may have been missed, so the window acted \
         on may not be the intended one"
    ))
}

/// A refusal on a pre-failure match carries both facts: the
/// refusal shape (so the host adds its elevation hint) with the
/// partial-enumeration note appended, instead of one silently
/// swallowing the other.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn window_op_failure_with_partial(
    refusal: WindowOpFailure,
    partial: Option<WindowOpFailure>,
) -> WindowOpFailure {
    match partial {
        None => refusal,
        Some(partial) => WindowOpFailure::Refused(format!(
            "{}; also, {}",
            refusal.message(),
            partial.message()
        )),
    }
}

/// Dedup key for the IF/WAIT FOR WINDOW partial-enumeration
/// warning (see [`window_match_partial_enumeration_warning`]).
pub const WINDOW_PARTIAL_ENUMERATION_KEY: &str = "windows-window-partial-enumeration";
/// Dedup key for the IF/WAIT FOR PROCESS partial-enumeration
/// warning (see [`process_match_partial_enumeration_warning`]).
pub const PROCESS_PARTIAL_ENUMERATION_KEY: &str = "windows-process-partial-enumeration";

/// Every warn-once key for a failed window enumeration, across
/// surfaces (picker list, lookup partial match, window ops,
/// MOVE-dialog probe): they all enumerate the same desktop
/// windows, so a clean enumeration on any surface ends the
/// failure episode for all of them. Re-arming only the
/// surface's own key left the others latched — a clean picker
/// scan after a playback failure meant the next playback
/// failure stayed silent (and vice versa). The window-operations
/// refusal key is not in the family: a clean enumeration proves
/// nothing about a refused operation.
pub const WINDOW_ENUMERATION_WARNING_KEYS: [&str; 4] = [
    "windows-window-list-unavailable",
    WINDOW_PARTIAL_ENUMERATION_KEY,
    "windows-window-enumeration-unavailable",
    "windows-window-info-unavailable",
];

/// Every warn-once key for a failed process enumeration (picker
/// list and playback partial match): same enumeration, same
/// cross-surface re-arm as [`WINDOW_ENUMERATION_WARNING_KEYS`].
pub const PROCESS_ENUMERATION_WARNING_KEYS: [&str; 2] = [
    "windows-process-list-unavailable",
    PROCESS_PARTIAL_ENUMERATION_KEY,
];

/// Re-arm callback for a partial-enumeration warning: invoked
/// with the warning's key when an enumeration completes cleanly,
/// so the host forgets the claimed identity and a later partial
/// failure warns again instead of staying suppressed for the
/// host's lifetime. `None` on surfaces with no host gate (the
/// headless/Test stderr dedup re-arms itself, see
/// [`forget_partial_enumeration_warning`]).
pub type PartialEnumerationRearm<'a> = Option<&'a dyn Fn(&str)>;

/// A clean enumeration ends the failure episode: re-arm the
/// partial-enumeration warning on both surfaces — the stderr
/// dedup slot here and, via `rearm`, the host's GUI gate — like
/// the picker-list and window-op warnings re-arm on their clean
/// outcomes. Repeats without an intervening clean enumeration
/// (WAIT polls) still warn once. Shared with the Linux `/proc`
/// lookup legs, which route their partial-scan warning the
/// same way.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn rearm_partial_enumeration_warning(key: &str, rearm: PartialEnumerationRearm<'_>) {
    forget_partial_enumeration_warning(key);
    if let Some(rearm) = rearm {
        rearm(key);
    }
}

/// Warn-once `(key, message)` for a window match collected before
/// enumeration failed partway (IF/WAIT FOR WINDOW existence, the
/// MOVE dialog's get-position probe): the match counts, but a
/// later matching window may have been missed.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn window_match_partial_enumeration_warning(title: &str, code: u32) -> (&'static str, String) {
    (
        WINDOW_PARTIAL_ENUMERATION_KEY,
        format!(
            "window {title:?} matched a window already found, but \
             enumerating the desktop windows failed partway \
             (EnumDesktopWindows failed with code {code}) — a later \
             matching window may have been missed"
        ),
    )
}

/// IF WINDOW EXISTS / WAIT FOR WINDOW decision over one
/// enumeration: a match collected before a partway failure still
/// counts (existence is proven) with a warn-once naming the
/// caption; no match plus a failure keeps the lookup throw naming
/// the caption, never a silent not-found.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn window_exists_from_enumeration(
    matched: bool,
    failure: Option<u32>,
    title: &str,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
) -> bool {
    if failure.is_none() {
        rearm_partial_enumeration_warning(WINDOW_PARTIAL_ENUMERATION_KEY, rearm);
    }
    match (matched, failure) {
        (true, Some(code)) => {
            let (key, msg) = window_match_partial_enumeration_warning(title, code);
            warn_partial_enumeration(warn, key, msg);
            true
        }
        (false, Some(code)) => panic!("{}", window_lookup_enumeration_failure(title, code)),
        (matched, None) => matched,
    }
}

/// Route a partial-enumeration warn-once: the caller's GUI sink on
/// playback (the host gate dedupes by key + message and the
/// caller stop-gates it), otherwise one deduplicated stderr line
/// per key + message for the headless / edit-dialog Test surface,
/// capped like the other pattern logs.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn warn_partial_enumeration(
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    key: &str,
    msg: String,
) {
    match warn {
        Some(sink) => sink(key, msg),
        None => {
            if warn_partial_enumeration_into(partial_enumeration_logged(), key, &msg) {
                crate::err_line!(
                    "openrecorder: warning: {}",
                    crate::host::bounded_warning_line(&msg)
                );
            }
        }
    }
}

/// Process-wide stderr dedup slot for partial-enumeration
/// warnings raised with no GUI sink (headless / edit-dialog
/// Test). Module-level, not function-local, so a clean
/// enumeration can re-arm it (see
/// [`forget_partial_enumeration_warning`]).
fn partial_enumeration_logged() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    LOGGED.get_or_init(|| std::sync::Mutex::new(Default::default()))
}

/// Claim one partial-enumeration identity in `logged`: whether
/// its stderr line is still owed. Capped like the other pattern
/// logs so endless distinct subjects cannot grow the set
/// without bound (past the cap, log every time as before).
fn warn_partial_enumeration_into(
    logged: &std::sync::Mutex<std::collections::HashSet<String>>,
    key: &str,
    msg: &str,
) -> bool {
    let identity = format!("{key}\0{msg}");
    let mut logged = logged.lock().unwrap_or_else(|e| e.into_inner());
    if logged.contains(&identity) {
        false
    } else {
        if logged.len() < 128 {
            logged.insert(identity);
        }
        true
    }
}

/// Re-arm every stderr-dedup identity claimed under `key`: the
/// enumeration recovered, so its next partway failure logs
/// again instead of staying silent for the process. Other keys
/// stay latched.
fn forget_partial_enumeration_warning(key: &str) {
    forget_partial_enumeration_warning_into(partial_enumeration_logged(), key);
}

/// [`forget_partial_enumeration_warning`] over an explicit slot,
/// for tests.
fn forget_partial_enumeration_warning_into(
    logged: &std::sync::Mutex<std::collections::HashSet<String>>,
    key: &str,
) {
    let prefix = format!("{key}\0");
    logged
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|identity| !identity.starts_with(&prefix));
}

/// IF WINDOW EXISTS / WAIT FOR WINDOW enumeration failure. The
/// throw itself is kept (a command error, not false-forever), but
/// the message names the searched caption instead of surfacing
/// the bare Win32 code alone.
pub fn window_lookup_enumeration_failure(title: &str, code: u32) -> String {
    format!(
        "could not check whether window {title:?} exists: the desktop \
         windows could not be enumerated (EnumDesktopWindows failed with \
         code {code}) — this is not a \"window not found\" result"
    )
}

/// Warn-once `(key, message)` for the edit-dialog window-picker
/// list when enumeration fails: the combo keeps whatever titles
/// were collected before the failure (possibly none) instead of
/// silently looking like a desktop with no windows.
pub fn window_list_enumeration_failure(code: u32) -> (&'static str, String) {
    (
        "windows-window-list-unavailable",
        format!(
            "the window list is unavailable (EnumDesktopWindows failed \
             with code {code}) — window-picker lists may be incomplete, \
             so type the window title by hand"
        ),
    )
}

/// IF PROCESS EXISTS / WAIT FOR PROCESS enumeration failure. The
/// throw itself is kept (a command error, not false-forever), but
/// the message names the searched process instead of surfacing
/// the bare Toolhelp32 stage error alone. `detail` is the stage
/// error from the snapshot walk.
pub fn process_enumeration_failure(searched: Option<&str>, detail: &str) -> String {
    match searched {
        Some(name) => format!(
            "could not check whether process {name:?} exists: the process \
             list could not be enumerated ({detail}) — this is not a \
             \"process not found\" result"
        ),
        None => format!(
            "the process list could not be enumerated ({detail}) — this \
             is not a \"process not found\" result"
        ),
    }
}

/// Warn-once `(key, message)` for the edit-dialog process-picker
/// list when enumeration fails: the names collected before the
/// failure plus this warning instead of a panic escaping the UI
/// thread or a silently empty/incomplete list that looks like the
/// whole machine.
pub fn process_list_enumeration_failure(detail: &str) -> (&'static str, String) {
    (
        "windows-process-list-unavailable",
        format!(
            "the process list is unavailable ({detail}) — process-picker \
             lists may be incomplete, so type the process name by hand"
        ),
    )
}

/// Warn-once `(key, message)` for a process match collected before
/// the snapshot walk failed partway: the match proves existence,
/// but the rest of the process list was never seen.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process_match_partial_enumeration_warning(
    searched: &str,
    detail: &str,
) -> (&'static str, String) {
    (
        PROCESS_PARTIAL_ENUMERATION_KEY,
        format!(
            "process {searched:?} matched a process already found, but \
             enumerating the process list failed partway ({detail}) — \
             the rest of the process list was not seen"
        ),
    )
}

/// Unchecked IF/WAIT FOR PROCESS decision over one enumeration
/// (`names` collected, `failure` the stage error when the walk
/// failed partway or outright): a match collected before the
/// failure still counts, with a warn-once naming the searched
/// process; no match plus a failure panics naming it instead of
/// reporting a not-found the scan cannot support. A total failure
/// (no names) panics before the pattern is evaluated, so an
/// invalid pattern never masks the enumeration failure; with
/// names collected, the matcher's invalid-pattern panic and
/// exact-match-first ordering are unchanged.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process_exists_from_enumeration(
    names: Vec<String>,
    failure: Option<String>,
    searched: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
) -> bool {
    process_exists_from_enumeration_stoppable(
        names,
        failure,
        searched,
        treat_as_regex,
        warn,
        rearm,
        &|| false,
    )
}

/// Stoppable form of [`process_exists_from_enumeration`]: a
/// stop landing during the enumeration or the candidate scan
/// abandons the WAIT FOR PROCESS poll with `false` and no
/// verdict — the enumeration-failure panic, the partway-match
/// warning and the clean-scan re-arm are all suppressed for
/// the abort the user asked for (an abandoned scan proves
/// nothing about recovery, so it must not re-arm either).
/// The poll loop re-checks the stop flag and ends the wait.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process_exists_from_enumeration_stoppable(
    names: Vec<String>,
    failure: Option<String>,
    searched: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> bool {
    if is_stopped() {
        return false;
    }
    if failure.is_none() {
        rearm_partial_enumeration_warning(PROCESS_PARTIAL_ENUMERATION_KEY, rearm);
    }
    if let Some(detail) = &failure {
        if names.is_empty() {
            panic!("{}", process_enumeration_failure(Some(searched), detail));
        }
    }
    let found = crate::backends::process_match::process_name_matches_warned_stoppable(
        &names,
        searched,
        treat_as_regex,
        warn,
        is_stopped,
    );
    if is_stopped() {
        return false;
    }
    match (found, failure) {
        (true, Some(detail)) => {
            let (key, msg) = process_match_partial_enumeration_warning(searched, &detail);
            warn_partial_enumeration(warn, key, msg);
            true
        }
        (false, Some(detail)) => {
            panic!("{}", process_enumeration_failure(Some(searched), &detail))
        }
        (found, None) => found,
    }
}

/// Test-button checked decision over one enumeration: `None` is
/// could-not-determine — an invalid pattern, or a failed/partial
/// scan with no match — distinct from a clean not-found
/// `Some(false)` and from a match collected before a partway
/// failure, `Some(true)` with a warn-once naming the process.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process_exists_checked_from_enumeration(
    names: Vec<String>,
    failure: Option<String>,
    searched: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
) -> Option<bool> {
    if failure.is_none() {
        rearm_partial_enumeration_warning(PROCESS_PARTIAL_ENUMERATION_KEY, rearm);
    }
    if failure.is_some() && names.is_empty() {
        return None;
    }
    match crate::backends::process_match::process_name_matches_checked_warned(
        &names,
        searched,
        treat_as_regex,
        warn,
    ) {
        Some(true) => {
            if let Some(detail) = &failure {
                let (key, msg) = process_match_partial_enumeration_warning(searched, detail);
                warn_partial_enumeration(warn, key, msg);
            }
            Some(true)
        }
        Some(false) if failure.is_some() => None,
        result => result,
    }
}

/// Checked IF PROCESS EXISTS playback decision over one
/// enumeration: `None` means an unevaluatable pattern ONLY (the
/// command layer reports it as an invalid regular expression). A
/// failed/partial scan with no match must not collapse into that
/// `None` — it panics naming the searched process, so the
/// playback `catch_unwind` reports the real cause instead of
/// blaming the pattern, and never as a silent not-found. A match
/// collected before a partway failure is `Some(true)` with a
/// warn-once naming the process. Pure seam so the distinctions
/// are unit-tested off Windows; the Toolhelp32 walk and the
/// warning sink (GUI queue vs headless stderr log) stay with the
/// caller.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process_exists_checked_playback(
    names: Vec<String>,
    failure: Option<String>,
    searched: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
) -> Option<bool> {
    process_exists_checked_playback_stoppable(
        names,
        failure,
        searched,
        treat_as_regex,
        warn,
        rearm,
        &|| false,
    )
}

/// Stoppable form of [`process_exists_checked_playback`]: a
/// stop landing during the enumeration or the candidate scan
/// abandons the check with `Some(false)` and no verdict —
/// the enumeration-failure panic, the partway-match warning
/// and the clean-scan re-arm are all suppressed for the
/// abort the user asked for (an abandoned scan proves
/// nothing about recovery, so it must not re-arm either).
/// The command layer re-checks the stop flag and applies no
/// branch jump.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process_exists_checked_playback_stoppable(
    names: Vec<String>,
    failure: Option<String>,
    searched: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
    rearm: PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    if is_stopped() {
        return Some(false);
    }
    if failure.is_none() {
        rearm_partial_enumeration_warning(PROCESS_PARTIAL_ENUMERATION_KEY, rearm);
    }
    if let Some(detail) = &failure {
        if names.is_empty() {
            panic!("{}", process_enumeration_failure(Some(searched), detail));
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::backends::process_match::process_name_matches_checked_warned_stoppable(
            &names,
            searched,
            treat_as_regex,
            warn,
            is_stopped,
        )
    }))
    .ok()
    .flatten();
    if is_stopped() {
        return Some(false);
    }
    match (result, failure) {
        (Some(true), Some(detail)) => {
            let (key, msg) = process_match_partial_enumeration_warning(searched, &detail);
            warn_partial_enumeration(warn, key, msg);
            Some(true)
        }
        (Some(false), Some(detail)) => {
            panic!("{}", process_enumeration_failure(Some(searched), &detail))
        }
        (result, _) => result,
    }
}

/// Interpret `SetThreadExecutionState`'s return value: it returns
/// the PREVIOUS execution-state flags, and `0` when the call fails.
/// A previous state is never legitimately `0` (a thread that never
/// set anything still reports `ES_CONTINUOUS`), so `0` unambiguously
/// means the keep-awake request was not applied.
pub fn execution_state_set_ok(previous: u32) -> bool {
    previous != 0
}

/// `IDC_WAIT` as a MAKEINTRESOURCE value (32514) — `is_wait_cursor`
/// compares `CURSORINFO.hCursor` against `LoadCursorW(NULL, 32514)`.
pub const IDC_WAIT_RESOURCE: usize = 32514;

/// `RASHelper.RASDialConnection` entry buffer: the UTF-16 entry name +
/// NUL terminator, zero-padded to 4096 units — the headroom mod.rs gives
/// `RasDialDlgW` so any write-back stays in bounds (the specified marshaled
/// buffer was exactly name+NUL; this is a deliberate, documented
/// widening). `Vec::resize` also TRUNCATES: an entry whose UTF-16
/// length exceeds the buffer is cut to 4096 units (possibly dropping
/// the NUL), matching the specified behaviour `entry.resize(4096, 0)` verbatim.
pub const RAS_ENTRY_BUFFER_UNITS: usize = 4096;

/// Interpret `RasDialDlgW`'s result: TRUE means the connection was
/// established; FALSE means it was not — the user cancelled the dial
/// dialog, or an error occurred and `RASDIALDLG.dwError` carries the
/// RAS/Win32 code (zero on a plain cancel). Discarding FALSE (the old
/// behaviour) let the macro run on believing the VPN was up after a
/// cancel or a failed dial, unlike the Linux `nmcli` / macOS
/// `scutil` arms, which report activation failure as a playback
/// error. Pure so the mapping is unit-testable off-Windows.
pub fn ras_dial_result(established: bool, dw_error: u32, entry_name: &str) -> Result<(), String> {
    if established {
        return Ok(());
    }
    if dw_error != 0 {
        Err(format!(
            "RasDialDlg failed connecting to {entry_name:?} (error {dw_error})"
        ))
    } else {
        Err(format!(
            "RasDialDlg did not establish a connection to {entry_name:?} \
             (cancelled or dismissed)"
        ))
    }
}

/// Playback-error text when `rasdlg.dll` itself cannot be loaded
/// for a DIAL-UP/VPN command: name the entry before the loader
/// detail, like [`ras_dial_result`] and the Linux/macOS activation
/// failures name their connection — the bare loader error
/// identifies none of a macro's several DIAL-UP/VPN commands.
pub fn ras_dll_load_failure(entry_name: &str, error_code: u32) -> String {
    format!(
        "RasDialDlg failed connecting to {entry_name:?} \
         (rasdlg.dll not found, LoadLibraryW error {error_code})"
    )
}

/// Playback-error text when `rasdlg.dll` loads but exports no
/// `RasDialDlgW`: name the entry, like [`ras_dll_load_failure`].
pub fn ras_export_missing_failure(entry_name: &str) -> String {
    format!(
        "RasDialDlg failed connecting to {entry_name:?} \
         (RasDialDlgW export not found in rasdlg.dll)"
    )
}

pub fn ras_entry_utf16_buffer(entry_name: &str) -> Vec<u16> {
    let mut entry: Vec<u16> = entry_name.encode_utf16().collect();
    entry.push(0);
    entry.resize(RAS_ENTRY_BUFFER_UNITS, 0);
    entry
}

// ---- process.rs: PROCESSENTRY32W.szExeFile decode ----

/// `szExeFile` -> `Process.ProcessName`: NUL-terminated UTF-16 decode,
/// then .NET's last-extension strip (see [`strip_process_name_extension`]).
/// `None` when the base is empty — Toolhelp32 can report an EMPTY
/// `szExeFile` for synthesized system processes (System/Idle, PID 0/4),
/// which the specified `Process.ProcessName` names but this implementation drops
/// (see the RESIDUAL note in `backends/windows/process.rs`).
pub fn process_name_from_sz_exe_file(units: &[u16]) -> Option<String> {
    // szExeFile is NUL-terminated UTF-16.
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let exe = String::from_utf16_lossy(&units[..len]);
    // `Process.ProcessName` strips the last extension of any kind.
    let base = strip_process_name_extension(&exe);
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

// ---- recorder.rs: hook-event -> Recorder dispatch decisions ----

/// `RecordedInput::Key` -> the `Recorder::on_*_key_event_at` route
/// (recorder.rs `dispatch_event`): `up` picks KeyUp/KeyDown;
/// `sys` (WM_SYSKEY* wParam) routes to `on_sys_key_event_at` — C#
/// `SysHook_KeyboardEvent` treats keyEventCode 261 differently from 257
/// (the empty-list/just-resumed skip only applies to 257).
pub struct RecordedKeyDispatch {
    pub vk: i32,
    pub event: KeyboardEventType,
    /// `true` -> `on_sys_key_event_at`; `false` -> `on_key_event_at`.
    pub sys: bool,
}

pub fn recorded_key_dispatch(vk: u32, up: bool, sys: bool) -> RecordedKeyDispatch {
    RecordedKeyDispatch {
        vk: vk as i32,
        event: if up {
            KeyboardEventType::KeyUp
        } else {
            KeyboardEventType::KeyDown
        },
        sys,
    }
}

/// `RecordedInput::Mouse` wheel branch -> the `WheelScroll` handed to
/// `Recorder::on_mouse_wheel_at` (recorder.rs): `raw_delta` is the
/// the specification whole-DWORD division result (see
/// [`crate::recording::windows_wheel_field_delta`]), `units_per_notch`
/// is [`crate::recording::WINDOWS_WHEEL_DELTA`] (120) and
/// `use_current_position` stays `false` — Windows records coords via
/// `RecordingMouse`, unlike the macOS `UseCurrentPositionIgnoreXY` path.
pub fn recorded_wheel_scroll(
    code: MouseEventCodes,
    raw_delta: i32,
) -> crate::recording::WheelScroll {
    crate::recording::WheelScroll {
        code,
        raw_delta,
        units_per_notch: crate::recording::WINDOWS_WHEEL_DELTA,
        use_current_position: false,
    }
}

// ---- input.rs: hotkey pump op classification ----

/// The unregister target a queued `HotkeyOp` represents for
/// `HotkeyManager::try_register`'s H1 inline-reentrancy drain
/// (input.rs). `HotkeyOp` itself lives behind `#[cfg(windows)]`, so the
/// decision is expressed over this plain enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyUnregister {
    /// Not an unregister op — `Register`/`CancelRegister`/`Shutdown`
    /// keep their FIFO position.
    NotUnregister,
    /// `HotkeyOp::Unregister { vk, mods }` for this chord.
    Chord(i32, HotkeyModifiers),
    /// `HotkeyOp::UnregisterAll`.
    All,
}

/// Whether a queued hotkey op must be applied BEFORE an inline
/// `RegisterHotKey` for `(target_vk, target_mods)` in `try_register`'s
/// pump-thread path: `UnregisterAll` always, `Unregister` only for the
/// same chord — a still-queued unregister submitted earlier must take
/// effect first or the inline register hits a chord the OS still holds.
/// Register/CancelRegister/Shutdown are left queued (a pending Register
/// for the same chord simply fails its own reply; `Shutdown` means
/// teardown is already draining).
pub fn pending_unregister_matches(
    op: HotkeyUnregister,
    target_vk: i32,
    target_mods: HotkeyModifiers,
) -> bool {
    match op {
        HotkeyUnregister::All => true,
        // Effective-chord match: a pending unregister spelled with
        // an alias VK still clears the way for registering the
        // same physical chord under the other spelling.
        HotkeyUnregister::Chord(v, m) => {
            canonical_hotkey_vk(v) == canonical_hotkey_vk(target_vk)
                && m.canonical() == target_mods.canonical()
        }
        HotkeyUnregister::NotUnregister => false,
    }
}

/// `GetDIBits` return check in `capture_screen_rgb24` (screen.rs): the
/// API returns the number of scan lines written; a SHORT read
/// (`0 < lines < h`) would leave the zeroed tail of the DIB buffer as
/// black pixels — false FIND PIXEL 000000 hits — so the capture requires
/// the full frame, not just "not a total failure".
pub fn dib_getdibits_fully_read(lines_returned: i32, height: i32) -> bool {
    lines_returned == height
}

// ---- EnumDesktopWindows title matcher (FindWindowByTitle / WindowExists) ----

/// The `FindWindowByTitle`/`GetHWndByCaption` matcher: a literal pattern
/// (case-insensitive full-match, then `Ext.Like` wildcard) or a
/// case-insensitive regex when `treat_as_regex` is set.
pub struct TitleMatcher {
    pattern: String,
    regex: Option<Regex>,
    /// A pattern using lookaround/backrefs/atomic groups, compiled with
    /// the `fancy-regex` backtracking engine (AC20 / DOC-4). `None` for
    /// plain patterns (those live in `regex`) and for patterns neither
    /// engine can evaluate (those set `unsupported_dotnet` instead).
    fancy: Option<fancy_regex::Regex>,
    /// A pattern using balancing groups or a capturing-lookaround
    /// conditional, compiled by the dedicated evaluator in
    /// `crate::balancing_regex` (AC20 / DOC-4). `None` for
    /// plain/fancy patterns and for unevaluatable ones.
    balancing: Option<crate::balancing_regex::BalancingRegex>,
    /// `Regex.IsMatch` threw `ArgumentException` on the first non-empty
    /// titled window — the specified enum callback has no catch, so an invalid
    /// pattern surfaces as a command error, not a wildcard fallback.
    /// Read by the enum callback in `backends/windows/window.rs`.
    pub invalid_regex: bool,
    /// The pattern uses .NET-only regex syntax that is valid C# but
    /// no engine here can evaluate
    /// (AC20). NOT an error: it matches nothing and never panics — unlike
    /// `invalid_regex`, which is reserved for patterns invalid in .NET
    /// too. `find_window_by_title` therefore returns `None` (the command
    /// no-ops) instead of erroring on a pattern the specified behaviour evaluates.
    /// (Lookaround/backrefs/atomic groups are NOT in this set any more:
    /// `fancy-regex` evaluates them via the `fancy` field.)
    pub unsupported_dotnet: bool,
}

impl TitleMatcher {
    /// `FindWindowByTitle`: regex uses `RegexOptions.IgnoreCase`;
    /// an invalid pattern throws inside `Regex.IsMatch` (no catch in
    /// `EnumRegexWindowsProc`). The C# non-regex leg is
    /// `Equals(Ordinal)` (case-SENSITIVE) `|| Like` — `Ext.Like` is
    /// itself case-insensitive and subsumes the equals check, so this
    /// port's case-insensitive full-match + `Like` is behaviour-
    /// equivalent (w9-low-triage text-commands F4: comment-only fix;
    /// earlier "OrdinalIgnoreCase" wording misdescribed the specified leg).
    pub fn is_match(&self, title: &str) -> bool {
        self.is_match_warned(title, None)
    }

    /// [`Self::is_match`] with the step-limit warning routed to
    /// `warn` (GUI queue on playback — CLOSE/SWITCH/MOVE enumerate
    /// every titled window, so a catastrophic pattern used to log
    /// per window per execution).
    pub fn is_match_warned(
        &self,
        title: &str,
        warn: crate::dotnet_regex::RegexWarningSink<'_>,
    ) -> bool {
        // Blank caption (invalid in every edit dialog, reachable
        // from a hand-edited file): match nothing. The empty
        // pattern `Like`/regex-matches every titled window and a
        // spaces-only one matches any title containing spaces, so
        // CLOSE/SWITCH/MOVE WINDOW — and the MOVE dialog's
        // get-size probe — would act on an arbitrary window. An
        // ignorable-only caption names nothing the same way (see
        // `window_caption_is_blank`).
        if window_caption_is_blank(&self.pattern) {
            return false;
        }
        if self.unsupported_dotnet {
            return false;
        }
        if let Some(re) = &self.regex {
            return re.is_match(title);
        }
        if let Some(re) = &self.fancy {
            return crate::dotnet_regex::fancy_is_match_warned(re, title, &self.pattern, warn);
        }
        if let Some(re) = &self.balancing {
            return re.is_match_warned(title, warn);
        }
        // Case-insensitive full-match, then Ext.Like wildcard.
        fold_case_simple(title) == fold_case_simple(&self.pattern) || like(title, &self.pattern)
    }
}

pub fn build_matcher(title: &str, treat_as_regex: bool) -> TitleMatcher {
    let unsupported =
        treat_as_regex && crate::dotnet_regex::unsupported_dotnet_syntax(title).is_some();
    let regex = if treat_as_regex {
        build_case_insensitive_regex(title)
    } else {
        None
    };
    let fancy = if treat_as_regex {
        build_case_insensitive_fancy_regex(title)
    } else {
        None
    };
    let balancing = if treat_as_regex {
        match crate::dotnet_regex::compile_user_regex(title, true) {
            crate::dotnet_regex::UserRegex::Balancing(re) => Some(re),
            _ => None,
        }
    } else {
        None
    };
    TitleMatcher {
        invalid_regex: treat_as_regex
            && regex.is_none()
            && fancy.is_none()
            && balancing.is_none()
            && !unsupported,
        unsupported_dotnet: unsupported,
        pattern: title.to_string(),
        regex,
        fancy,
        balancing,
    }
}

/// `new Regex(title, RegexOptions.IgnoreCase)`; invalid pattern -> None
/// (the specified `catch { match = false }`). .NET-only syntax (AC20) also yields
/// `None` — callers that need the distinction use [`build_matcher`], whose
/// `unsupported_dotnet` flag separates "valid C#, unevaluatable here" from
/// "invalid in .NET too". Patterns needing the backtracking engine yield
/// `None` here and live in [`build_case_insensitive_fancy_regex`] instead.
pub fn build_case_insensitive_regex(pattern: &str) -> Option<Regex> {
    match crate::dotnet_regex::compile_user_regex(pattern, true) {
        crate::dotnet_regex::UserRegex::Ready(re) => Some(re),
        _ => None,
    }
}

/// `fancy-regex` twin of [`build_case_insensitive_regex`]: `Some` for
/// patterns using lookaround/backrefs/atomic groups, `None` otherwise
/// (plain patterns live in the `regex` crate; unevaluatable/invalid ones
/// are `None` here too — [`build_matcher`] tells them apart).
pub fn build_case_insensitive_fancy_regex(pattern: &str) -> Option<fancy_regex::Regex> {
    match crate::dotnet_regex::compile_user_regex(pattern, true) {
        crate::dotnet_regex::UserRegex::Fancy(re) => Some(re),
        _ => None,
    }
}

// ---- WH_KEYBOARD_LL / WH_MOUSE_LL hook-message decoding ----
//
// The `extern "system"` procs in `backends/windows/input.rs` and the
// `dispatch_event` match in `backends/windows/recorder.rs` reduce to
// these pure decisions; the WM_* values are the winuser.h message ids.

/// `WM_KEYDOWN`.
#[allow(dead_code)] // referenced by tests + documents the message-id table
pub const WM_KEYDOWN_MSG: u32 = 0x0100;
/// `WM_KEYUP`.
#[allow(dead_code)]
pub const WM_KEYUP_MSG: u32 = 0x0101;
/// `WM_SYSKEYDOWN`.
pub const WM_SYSKEYDOWN_MSG: u32 = 0x0104;
/// `WM_SYSKEYUP`.
pub const WM_SYSKEYUP_MSG: u32 = 0x0105;
/// `WM_MOUSEMOVE`.
pub const WM_MOUSEMOVE_MSG: u32 = 0x0200;
/// `WM_LBUTTONDOWN`.
pub const WM_LBUTTONDOWN_MSG: u32 = 0x0201;
/// `WM_LBUTTONUP`.
pub const WM_LBUTTONUP_MSG: u32 = 0x0202;
/// `WM_RBUTTONDOWN`.
pub const WM_RBUTTONDOWN_MSG: u32 = 0x0204;
/// `WM_RBUTTONUP`.
pub const WM_RBUTTONUP_MSG: u32 = 0x0205;
/// `WM_MBUTTONDOWN`.
pub const WM_MBUTTONDOWN_MSG: u32 = 0x0207;
/// `WM_MBUTTONUP`.
pub const WM_MBUTTONUP_MSG: u32 = 0x0208;
/// `WM_MOUSEWHEEL`.
pub const WM_MOUSEWHEEL_MSG: u32 = 0x020A;
/// `WM_MOUSEHWHEEL`.
pub const WM_MOUSEHWHEEL_MSG: u32 = 0x020E;

/// Decoded `KBDLLHOOKSTRUCT` bits for one WH_KEYBOARD_LL callback —
/// the pure half of `kbd_hook_proc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KbdHookEvent {
    /// `LLKHF_UP` set — this is a key release.
    pub up: bool,
    /// `wParam` was `WM_SYSKEYDOWN`/`WM_SYSKEYUP` — C#
    /// `SysHook_KeyboardEvent` treats keyEventCode 261 differently from
    /// 257 (the empty-list/just-resumed skip only applies to 257).
    pub sys: bool,
}

/// `up`/`sys` for a keyboard hook callback: `up` is the `LLKHF_UP` flag
/// bit; `sys` is the wParam message being a `WM_SYSKEY*` message.
pub fn kbd_hook_event(flags: u32, msg: u32) -> KbdHookEvent {
    KbdHookEvent {
        up: flags & LLKHF_UP != 0,
        sys: matches!(msg, WM_SYSKEYDOWN_MSG | WM_SYSKEYUP_MSG),
    }
}

/// WH_MOUSE_LL `wParam` -> recorder dispatch decision — the pure half of
/// `WinInputRecorder::dispatch_event`'s mouse match (recorder.rs).
/// `Wheel` carries the resolved `MouseEventCodes` (`Wheel` for
/// `WM_MOUSEWHEEL`, `HorizontalWheel` for `WM_MOUSEHWHEEL`); every other
/// message is `Other(msg)` verbatim like the specified `(MouseEventCodes)` cast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedMouseDispatch {
    Move,
    Button(MouseEventCodes),
    Wheel(MouseEventCodes),
    Other(i32),
}

pub fn recorded_mouse_dispatch(msg: u32) -> RecordedMouseDispatch {
    match msg {
        WM_MOUSEMOVE_MSG => RecordedMouseDispatch::Move,
        WM_LBUTTONDOWN_MSG => RecordedMouseDispatch::Button(MouseEventCodes::LeftButtonDown),
        WM_LBUTTONUP_MSG => RecordedMouseDispatch::Button(MouseEventCodes::LeftButtonUp),
        WM_RBUTTONDOWN_MSG => RecordedMouseDispatch::Button(MouseEventCodes::RightButtonDown),
        WM_RBUTTONUP_MSG => RecordedMouseDispatch::Button(MouseEventCodes::RightButtonUp),
        WM_MBUTTONDOWN_MSG => RecordedMouseDispatch::Button(MouseEventCodes::MiddleButtonDown),
        WM_MBUTTONUP_MSG => RecordedMouseDispatch::Button(MouseEventCodes::MiddleButtonUp),
        WM_MOUSEWHEEL_MSG => RecordedMouseDispatch::Wheel(MouseEventCodes::Wheel),
        WM_MOUSEHWHEEL_MSG => RecordedMouseDispatch::Wheel(MouseEventCodes::HorizontalWheel),
        other => RecordedMouseDispatch::Other(other as i32),
    }
}

/// Pure core of `windows/screen.rs::virtual_screen_bounds`: virtual-screen origin +
/// size to `(left, top, right, bottom)` edges, falling back to the
/// primary rect `(0, 0, primary_w, primary_h)` on an empty virtual
/// size. Compiled on every platform so the geometry is unit-tested
/// off-Windows.
pub(crate) fn virtual_bounds_from_metrics(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    primary_w: i32,
    primary_h: i32,
) -> (i32, i32, i32, i32) {
    if w > 0 && h > 0 {
        (x, y, x.saturating_add(w), y.saturating_add(h))
    } else {
        (0, 0, primary_w, primary_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_flags_match_csharp_switch() {
        assert_eq!(
            mouse_button_dword_flags(MouseEventCodes::LeftButtonDown),
            Some(MOUSEEVENTF_LEFTDOWN)
        );
        assert_eq!(
            mouse_button_dword_flags(MouseEventCodes::MiddleButtonUp),
            Some(MOUSEEVENTF_MIDDLEUP)
        );
        assert_eq!(
            mouse_button_dword_flags(MouseEventCodes::HorizontalWheel),
            Some(MOUSEEVENTF_HWHEEL)
        );
        assert_eq!(mouse_button_dword_flags(MouseEventCodes::Move), None);
        assert_eq!(mouse_button_dword_flags(MouseEventCodes::Click), None);
    }

    #[test]
    fn shift_vk_quirk() {
        assert_eq!(keyboard_send_vk(16), 161);
        assert_eq!(keyboard_send_vk(160), 161);
        assert_eq!(keyboard_send_vk(65), 65);
        assert_eq!(keyboard_send_vk(162), 162);
    }

    #[test]
    fn extended_vk_ranges() {
        for vk in [33, 46, 91, 93, 96, 105] {
            assert!(is_extended_vk(vk), "vk {vk} should be extended");
        }
        for vk in [0, 32, 47, 90, 94, 95, 106, 144] {
            assert!(!is_extended_vk(vk), "vk {vk} should not be extended");
        }
    }

    #[test]
    fn key_flags() {
        assert_eq!(keyboard_event_flags(65, false), 0);
        assert_eq!(keyboard_event_flags(65, true), KEYBD_EVENT_FLAG_KEYUP);
        assert_eq!(keyboard_event_flags(46, false), KEYBD_EVENT_FLAG_EXTENDED);
        assert_eq!(
            keyboard_event_flags(46, true),
            KEYBD_EVENT_FLAG_EXTENDED | KEYBD_EVENT_FLAG_KEYUP
        );
        // VK_RETURN (13) is NOT in the extended ranges.
        assert_eq!(keyboard_event_flags(13, false), 0);
    }

    #[test]
    fn keybd_event_flags_always_extended() {
        // SendControlV passes flags 1 (down) / 3 (up) to keybd_event for
        // BOTH VK_LCONTROL and 'V' — extended is forced even for VKs
        // outside `is_extended_vk` ranges.
        assert_eq!(keybd_event_flags(false), KEYBD_EVENT_FLAG_EXTENDED);
        assert_eq!(
            keybd_event_flags(true),
            KEYBD_EVENT_FLAG_EXTENDED | KEYBD_EVENT_FLAG_KEYUP
        );
        // Down has no KEYUP bit.
        assert_eq!(keybd_event_flags(false) & KEYBD_EVENT_FLAG_KEYUP, 0);
    }

    #[test]
    fn abs_coord_normalization() {
        // Primary-monitor style: origin 0, width 100. The last
        // pixel does not normalize to 65535 — see the fn doc: the
        // value only has to map back to that pixel under
        // `extent * abs / 65536`, and 64881 is the smallest that
        // does for x=99 (65535 would too, but no in-range pixel
        // needs it).
        assert_eq!(abs_coord_65535(0, 0, 100), 0);
        assert_eq!(abs_coord_65535(99, 0, 100), 64881);
        assert_eq!(abs_coord_65535(50, 0, 100), 32768);
        // Negative virtual origin (monitor left of primary).
        assert_eq!(abs_coord_65535(-1920, -1920, 3840), 0);
        assert_eq!(abs_coord_65535(1919, -1920, 3840), 65519);
        // Out-of-range clamps to the nearest edge pixel.
        assert_eq!(abs_coord_65535(-5000, 0, 100), 0);
        assert_eq!(abs_coord_65535(99999, 0, 100), 64881);
        assert_eq!(abs_coord_65535(10, 0, 1), 0);
        assert_eq!(abs_coord_65535(10, 0, 0), 0);
    }

    #[test]
    fn abs_coord_lands_on_the_requested_pixel() {
        // Windows converts an absolute coordinate back to a pixel
        // as `extent * abs / 65536` (integer division), so the
        // normalized value chosen here must survive that mapping
        // for every pixel of the virtual screen — otherwise a
        // recorded click replays one pixel left/up of where it was
        // recorded (on a 1920-wide screen the old
        // `rel * 65535 / (extent - 1)` truncation sent x=1 to
        // abs=34, which maps back to x=0).
        for (origin, extent) in [
            (0, 100),
            (0, 1080),
            (0, 1920),
            (0, 2560),
            (-1920, 3840),
            (-3840, 5760),
        ] {
            for rel in 0..extent {
                let abs = i64::from(abs_coord_65535(origin + rel, origin, extent));
                assert_eq!(
                    i64::from(extent) * abs / 65536,
                    i64::from(rel),
                    "origin={origin} extent={extent} rel={rel} abs={abs}"
                );
            }
        }
    }

    #[test]
    fn hotkey_fs_modifiers_masks_stray_bits() {
        use HotkeyModifiers as M;
        assert_eq!(hotkey_fs_modifiers(M::NONE), 0);
        assert_eq!(hotkey_fs_modifiers(M(15)), 15);
        // Stray bits / MOD_NOREPEAT / negatives never reach
        // RegisterHotKey: the chord arms as its defined flags.
        assert_eq!(hotkey_fs_modifiers(M(271)), 15);
        assert_eq!(hotkey_fs_modifiers(M(0x4000 | 2)), 2);
        assert_eq!(hotkey_fs_modifiers(M(-14)), 2);
    }

    #[test]
    fn hotkey_id_wrap() {
        assert_eq!(hotkey_next_id(1), 2);
        assert_eq!(hotkey_next_id(HOTKEY_ID_MAX - 1), HOTKEY_ID_MAX);
        assert_eq!(hotkey_next_id(HOTKEY_ID_MAX), 1);
        assert_eq!(hotkey_next_id(HOTKEY_ID_MAX + 5), 1);
    }

    #[test]
    fn strip_process_name_extension_matches_process_name() {
        assert_eq!(strip_process_name_extension("notepad.exe"), "notepad");
        assert_eq!(strip_process_name_extension("foo.com"), "foo");
        assert_eq!(strip_process_name_extension("foo.bar.exe"), "foo.bar");
        assert_eq!(strip_process_name_extension("chrome"), "chrome");
        assert_eq!(strip_process_name_extension(".hidden"), "");
        assert_eq!(strip_process_name_extension("foo."), "foo.");
        assert_eq!(strip_process_name_extension(".."), "..");
        assert_eq!(
            strip_process_name_extension("archive.tar.gz"),
            "archive.tar"
        );
    }

    // ---- clipboard format filter ----

    #[test]
    fn clipboard_snapshot_filter_skips_gdi_handle_formats() {
        // CF_BITMAP=2, CF_PALETTE=9, CF_ENHMETAFILE=14 carry GDI handles,
        // not HGLOBALs — rejected.
        for f in [2u32, 9, 14] {
            assert!(!clipboard_format_is_snapshotable(f), "format {f}");
        }
        // Everything else round-trips: CF_TEXT=1, CF_METAFILEPICT=3
        // (an HGLOBAL METAFILEPICT struct — the reference behaviour
        // round-trips it), CF_UNICODETEXT=13, and registered/private
        // formats.
        for f in [0u32, 1, 3, 8, 13, 17, 0xC000_0001] {
            assert!(clipboard_format_is_snapshotable(f), "format {f}");
        }
    }

    #[test]
    fn clipboard_snapshot_partial_splits_skipped_only_from_empty() {
        // Truly empty clipboard: nothing skipped, nothing
        // retained — a clean snapshot restoring the empty state.
        assert!(!clipboard_snapshot_is_partial(false, false, 0));
        // Only skipped GDI-handle formats: nothing retained to
        // restore, so the snapshot is partial and must warn
        // instead of clearing the contents quietly.
        assert!(clipboard_snapshot_is_partial(false, true, 0));
        // Skipped beside retained (the synthesized HGLOBAL
        // counterpart was copied): quiet.
        assert!(!clipboard_snapshot_is_partial(false, true, 1));
        // An enumeration/copy failure is partial regardless.
        assert!(clipboard_snapshot_is_partial(true, false, 3));
    }

    #[test]
    fn clipboard_snapshot_budget_bounds_total_before_copy() {
        // Under and exactly at the cap accumulate; one byte past
        // it (in one format or across several) refuses, as does
        // a size that would overflow the running total.
        assert_eq!(clipboard_snapshot_budget_add(0, 10, 32), Some(10));
        assert_eq!(clipboard_snapshot_budget_add(22, 10, 32), Some(32));
        assert_eq!(clipboard_snapshot_budget_add(23, 10, 32), None);
        assert_eq!(clipboard_snapshot_budget_add(0, 33, 32), None);
        assert_eq!(clipboard_snapshot_budget_add(0, 0, 0), Some(0));
        assert_eq!(
            clipboard_snapshot_budget_add(usize::MAX, 1, usize::MAX),
            None
        );
    }

    #[test]
    fn clipboard_text_formats_cover_oem_and_locale() {
        // Clipboard.SetDataObject(string) compatibility: the OLE clipboard
        // publishes CF_UNICODETEXT + CF_TEXT + CF_OEMTEXT + CF_LOCALE.
        assert_eq!(
            CLIPBOARD_TEXT_FORMATS,
            [CF_UNICODETEXT, CF_TEXT, CF_OEMTEXT, CF_LOCALE]
        );
        assert_eq!(CF_UNICODETEXT, 13);
        assert_eq!(CF_TEXT, 1);
        assert_eq!(CF_OEMTEXT, 7);
        assert_eq!(CF_LOCALE, 16);
    }

    #[test]
    fn utf16_lossy_utf8_len_capped_bounds_before_alloc() {
        // ASCII, 2-byte and 3-byte BMP, a surrogate pair (4 bytes),
        // and lone surrogates (U+FFFD, 3 bytes each) — the exact
        // lengths `String::from_utf16_lossy` would produce.
        let units: Vec<u16> = "a\u{e9}\u{20ac}\u{1f600}".encode_utf16().collect();
        assert_eq!(utf16_lossy_utf8_len_capped(&units, usize::MAX), Some(10));
        assert_eq!(
            String::from_utf16_lossy(&units).len(),
            utf16_lossy_utf8_len_capped(&units, usize::MAX).unwrap()
        );
        assert_eq!(utf16_lossy_utf8_len_capped(&[0xD800], 3), Some(3));
        assert_eq!(utf16_lossy_utf8_len_capped(&[0xDC00], 3), Some(3));
        assert_eq!(
            utf16_lossy_utf8_len_capped(&[0xD800, b'a' as u16], 4),
            Some(4)
        );
        // Exactly at the cap passes; one byte past it is refused
        // without the caller allocating the text.
        assert_eq!(utf16_lossy_utf8_len_capped(&units, 10), Some(10));
        assert_eq!(utf16_lossy_utf8_len_capped(&units, 9), None);
        assert_eq!(utf16_lossy_utf8_len_capped(&[], 0), Some(0));
    }

    #[test]
    fn clipboard_locale_payload_is_little_endian_dword() {
        // en-US input language 0x0409 -> bytes 09 04 00 00, the exact
        // 4-byte GlobalSize the synthesized CF_LOCALE carries.
        assert_eq!(clipboard_locale_payload(0x0409), [0x09, 0x04, 0x00, 0x00]);
        assert_eq!(clipboard_locale_payload(0), [0, 0, 0, 0]);
    }

    // ---- enum-window title matcher ----

    #[test]
    fn title_matcher_literal_is_case_insensitive() {
        let m = build_matcher("Notepad", false);
        assert!(!m.invalid_regex);
        assert!(m.is_match("notepad"));
        assert!(m.is_match("NOTEPAD"));
        // Ext.Like is UNANCHORED: the literal is a substring match too.
        assert!(m.is_match("Untitled - Notepad"));
        assert!(!m.is_match("Note pad"));
        assert!(!m.is_match("wordpad"));
    }

    #[test]
    fn title_matcher_blank_caption_matches_nothing() {
        // Hand-edited blank caption (the dialogs reject it): the
        // empty pattern would `Like`/regex-match every titled
        // window and a spaces-only one any title containing
        // spaces, so CLOSE/SWITCH/MOVE (and the get-size probe)
        // acted on an arbitrary window. Explicit match-any
        // spellings keep working. A caption of only
        // collation-ignorable chars names nothing too: it must
        // not match even a title literally containing the soft
        // hyphen, or the invisible caption acts on that window.
        for blank in ["", "   ", "\t", "\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}"] {
            for regex in [false, true] {
                let m = build_matcher(blank, regex);
                assert!(!m.invalid_regex);
                assert!(!m.is_match("Untitled - Notepad"), "{blank:?} regex={regex}");
                assert!(
                    !m.is_match("Untitled\u{AD} - Notepad"),
                    "{blank:?} regex={regex}"
                );
            }
        }
        assert!(build_matcher("*", false).is_match("Untitled - Notepad"));
        assert!(build_matcher(".*", true).is_match("Untitled - Notepad"));
    }

    #[test]
    fn title_matcher_greek_final_sigma_both_arms() {
        // The wildcard arm and the regex arm must agree on case
        // equivalence: final sigma folds with sigma/capital sigma,
        // so CLOSE/SWITCH/MOVE find a Greek-titled window with the
        // TreatAsRegex box either way.
        let lit = build_matcher("οδος", false);
        assert!(lit.is_match("ΟΔΟΣ"));
        let re = build_matcher("οδος", true);
        assert!(re.is_match("ΟΔΟΣ"));
    }

    #[test]
    fn title_matcher_literal_like_wildcards() {
        // Non-regex falls through to Ext.Like when the literal
        // OrdinalIgnoreCase compare fails — `*`/`?` are wildcards and the
        // match is unanchored + case-insensitive.
        let m = build_matcher("*notepad*", false);
        assert!(m.is_match("Untitled - Notepad"));
        assert!(m.is_match("NOTEPAD"));
        assert!(!m.is_match("wordpad"));
        let q = build_matcher("Notep?d", false);
        assert!(q.is_match("notepad"));
        assert!(!q.is_match("notead"));
    }

    #[test]
    fn title_matcher_regex_is_ignore_case_and_unanchored() {
        let m = build_matcher("note.*pad", true);
        assert!(!m.invalid_regex);
        assert!(m.is_match("Notepad"));
        // RegexOptions.IgnoreCase + unanchored IsMatch: matches inside a
        // longer title.
        assert!(m.is_match("NOTEPAD.exe - x"));
        assert!(!m.is_match("wordpad"));
    }

    #[test]
    fn title_matcher_regex_escape_letter_case_is_syntax() {
        // IgnoreCase folds literal letters only: escape-letter
        // case stays syntax, so `report \d` and `Report \D` match
        // disjoint titles. The edit dialogs rely on this when
        // they preselect a listed title case-exactly in regex
        // mode — a case-insensitive preselect syncing the field
        // text from the list would flip the escape on an
        // untouched OK.
        let digit = build_matcher(r"report \d", true);
        assert!(digit.is_match("Report 7"));
        assert!(!digit.is_match("Report x"));
        let non_digit = build_matcher(r"Report \D", true);
        assert!(non_digit.is_match("report x"));
        assert!(!non_digit.is_match("report 7"));
    }

    #[test]
    fn title_matcher_invalid_regex_flags_instead_of_matching() {
        // `Regex.IsMatch` throws ArgumentException on the first titled
        // window — the matcher must flag `invalid_regex` (the enum proc
        // turns it into a post-enum panic), NOT degrade to wildcard.
        let m = build_matcher("([unclosed", true);
        assert!(m.invalid_regex);
        assert!(m.regex.is_none());
        // Non-regex mode never flags, even for regex-looking patterns.
        let lit = build_matcher("([unclosed", false);
        assert!(!lit.invalid_regex);
        // A VALID regex pattern does not flag.
        let ok = build_matcher("a+b", true);
        assert!(!ok.invalid_regex);
        assert!(ok.is_match("xxabbb"));
    }

    #[test]
    fn title_matcher_lookahead_evaluates() {
        // DOC-4/AC20: a lookahead is valid .NET and `fancy-regex`
        // evaluates it now — no `unsupported_dotnet`, no `invalid_regex`,
        // and the gated text decides the match.
        let m = build_matcher("notepad(?= - x)", true);
        assert!(!m.unsupported_dotnet);
        assert!(!m.invalid_regex);
        assert!(m.regex.is_none());
        assert!(m.fancy.is_some());
        assert!(m.is_match("Notepad - x"));
        assert!(!m.is_match("Notepad - y"));
    }

    #[test]
    fn title_matcher_still_unsupported_syntax_matches_nothing_without_flagging() {
        // A general-expression condition is not a .NET construct
        // (only group references and lookarounds are), and no
        // engine here evaluates it. The matcher must report no
        // match WITHOUT setting `invalid_regex` — that flag is
        // reserved for patterns invalid in .NET too (the enum proc
        // panics on it).
        let m = build_matcher("(?(a|b)c|d)notepad", true);
        assert!(m.unsupported_dotnet);
        assert!(!m.invalid_regex);
        assert!(m.regex.is_none());
        assert!(m.fancy.is_none());
        assert!(!m.is_match("notepad"));
        assert!(!m.is_match("cnotepad"));
        // An explicitly numbered group past the old 10,000 sanity
        // bound evaluates now (sparse capture slots).
        let m_big = build_matcher("(?<d>x)(?<-d>)(?<10001>y)notepad", true);
        assert!(!m_big.unsupported_dotnet);
        assert!(!m_big.invalid_regex);
        assert!(m_big.is_match("xynotepad"));
        assert!(!m_big.is_match("notepad"));
        // Class subtraction inside a balancing pattern evaluates
        // now: b is excluded from the class.
        let m2 = build_matcher("(?<d>x)(?<-d>)[a-z-[b]]notepad", true);
        assert!(!m2.unsupported_dotnet);
        assert!(!m2.invalid_regex);
        assert!(m2.is_match("xanotepad"));
        assert!(!m2.is_match("xbnotepad"));
    }

    #[test]
    fn title_matcher_balancing_group_evaluates() {
        // DOC-4/AC20: balancing groups evaluate now — no
        // `unsupported_dotnet`, no `invalid_regex`, and the stack
        // discipline decides the match.
        let m = build_matcher(r"^\((?<depth>)[^()]*\)(?<-depth>)$", true);
        assert!(!m.unsupported_dotnet);
        assert!(!m.invalid_regex);
        assert!(m.balancing.is_some());
        assert!(m.is_match("(notes)"));
        assert!(!m.is_match("(notes"));
        assert!(!m.is_match("notes)"));
    }

    #[test]
    fn title_matcher_step_limit_abort_warns_through_sink() {
        // CLOSE/SWITCH/MOVE WINDOW enumerate every titled window
        // through this matcher: a catastrophic pattern used to log
        // to stderr per window per execution (twice for MOVE) and
        // never reach the GUI. The warned variant queues the
        // warn-once warning with a per-pattern key and identical
        // message, so the host gate dedupes; no-match unchanged.
        let title = format!("{}b", "a".repeat(24));
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        let fancy_pat = r"^(a+)+\1$";
        let m = build_matcher(fancy_pat, true);
        for _ in 0..2 {
            assert!(!m.is_match_warned(&title, Some(&sink)));
        }
        let balancing_pat = r"(?n)^(a+)+$";
        let m = build_matcher(balancing_pat, true);
        assert!(!m.is_match_warned(&title, Some(&sink)));
        let seen = warnings.borrow();
        assert_eq!(seen.len(), 3, "warnings: {seen:?}");
        assert_eq!(seen[0].0, format!("regex-match-aborted:{fancy_pat}"));
        assert_eq!(seen[0], seen[1], "identical key+message dedupes");
        assert_eq!(seen[2].0, format!("regex-match-aborted:{balancing_pat}"));
    }

    #[test]
    fn title_matcher_dotnet_named_group_matches() {
        // DOC-4/AC20: .NET's `(?<name>…)` spelling translates to Rust's
        // `(?P<name>…)` and matches exactly.
        let m = build_matcher("(?<w>not)epad", true);
        assert!(!m.unsupported_dotnet);
        assert!(!m.invalid_regex);
        assert!(m.is_match("Notepad"));
        assert!(!m.is_match("wordpad"));
        let m2 = build_matcher("(?'w'not)epad", true);
        assert!(m2.is_match("Untitled - Notepad"));
    }

    // ---- keyboard hook decoding ----

    #[test]
    fn kbd_hook_event_up_flag_and_sys_messages() {
        // LLKHF_UP alone decides `up`, regardless of the message.
        assert_eq!(
            kbd_hook_event(LLKHF_UP, WM_KEYDOWN_MSG),
            KbdHookEvent {
                up: true,
                sys: false
            }
        );
        // Injected/extended flag bits do not affect `up`.
        assert_eq!(
            kbd_hook_event(0x10 | 0x20, WM_KEYUP_MSG),
            KbdHookEvent {
                up: false,
                sys: false
            }
        );
        // WM_SYSKEY* messages mark `sys` for BOTH down and up.
        for msg in [WM_SYSKEYDOWN_MSG, WM_SYSKEYUP_MSG] {
            for flags in [0u32, LLKHF_UP] {
                let e = kbd_hook_event(flags, msg);
                assert!(e.sys, "msg {msg:#x} flags {flags:#x}");
                assert_eq!(e.up, flags & LLKHF_UP != 0);
            }
        }
        // Plain key messages are never `sys`.
        for msg in [WM_KEYDOWN_MSG, WM_KEYUP_MSG, 0x0201] {
            assert!(!kbd_hook_event(0, msg).sys, "msg {msg:#x}");
        }
    }

    // ---- mouse hook dispatch table ----

    #[test]
    fn recorded_mouse_dispatch_maps_all_known_messages() {
        assert_eq!(
            recorded_mouse_dispatch(WM_MOUSEMOVE_MSG),
            RecordedMouseDispatch::Move
        );
        for (msg, code) in [
            (WM_LBUTTONDOWN_MSG, MouseEventCodes::LeftButtonDown),
            (WM_LBUTTONUP_MSG, MouseEventCodes::LeftButtonUp),
            (WM_RBUTTONDOWN_MSG, MouseEventCodes::RightButtonDown),
            (WM_RBUTTONUP_MSG, MouseEventCodes::RightButtonUp),
            (WM_MBUTTONDOWN_MSG, MouseEventCodes::MiddleButtonDown),
            (WM_MBUTTONUP_MSG, MouseEventCodes::MiddleButtonUp),
        ] {
            assert_eq!(
                recorded_mouse_dispatch(msg),
                RecordedMouseDispatch::Button(code),
                "msg {msg:#x}"
            );
        }
        assert_eq!(
            recorded_mouse_dispatch(WM_MOUSEWHEEL_MSG),
            RecordedMouseDispatch::Wheel(MouseEventCodes::Wheel)
        );
        assert_eq!(
            recorded_mouse_dispatch(WM_MOUSEHWHEEL_MSG),
            RecordedMouseDispatch::Wheel(MouseEventCodes::HorizontalWheel)
        );
    }

    #[test]
    fn recorded_mouse_dispatch_passes_unknown_messages_verbatim() {
        // `(MouseEventCodes)mouseEventCode` — XBUTTON (523-525) and
        // any other unrecognized hook message survives as `Other(msg)`,
        // NOT filtered to a known button.
        for msg in [0x020Bu32, 0x020Cu32, 523, 524, 525, 0xFFFF_FFFF] {
            assert_eq!(
                recorded_mouse_dispatch(msg),
                RecordedMouseDispatch::Other(msg as i32),
                "msg {msg:#x}"
            );
        }
    }

    // ---- wheel delta ----

    #[test]
    fn windows_wheel_field_delta_signed_division_edges() {
        use crate::recording::windows_wheel_field_delta;
        // Positive delta, clean low word: 120 << 16 / 65536 = 120.
        assert_eq!(windows_wheel_field_delta(0x0078_0000), 120);
        // Negative delta truncates toward zero like C# int division.
        assert_eq!(windows_wheel_field_delta(0xFF88_0000), -120);
        // The WHOLE DWORD is divided — the low MK_* word stays in, so a
        // negative delta with modifier flags records a different raw
        // value than the cross-platform design's clean-high-word read.
        // 0xFF880008 as i32 = -7_864_312; /65536 = -119 (trunc toward 0).
        assert_eq!(windows_wheel_field_delta(0xFF88_0008), -119);
        assert_eq!(windows_wheel_field_delta(0xFF88_0000), -120);
        // Positive deltas are unaffected in practice (low word < 65536
        // can't push the quotient across a boundary the same way, but
        // the raw value DOES include it: 0x00780004 -> 120).
        assert_eq!(windows_wheel_field_delta(0x0078_0004), 120);
        // Zero and tiny magnitudes.
        assert_eq!(windows_wheel_field_delta(0), 0);
        assert_eq!(windows_wheel_field_delta(0x0000_FFFF), 0);
        // i32::MIN high word — the extreme negative delta.
        assert_eq!(windows_wheel_field_delta(0x8000_0000), -32768);
        // -1 / 65536 truncates toward zero (same as C# int division) -> 0.
        assert_eq!(windows_wheel_field_delta(0xFFFF_FFFF), 0);
    }

    // ---- keycode tables (primitives VK <-> name round-trips) ----

    #[test]
    fn vk_key_name_tables_round_trip_both_directions() {
        use crate::primitives::{key_name_by_vk, vk_by_key_name};
        // Every VK 0..=0xFF: key_name_by_vk emits either a table name
        // (all present in vk_by_key_name's inverse table, including the
        // Enter/PageUP/PageDOWN aliases) or "KeyCode<n>" which parses
        // back to n — the round-trip must be exact.
        for vk in 0..=0xFFi32 {
            let name = key_name_by_vk(vk);
            let back = vk_by_key_name(&name);
            assert_eq!(back, vk, "vk {vk} -> {name:?} -> {back}");
        }
        // Spot-check the documented alias pairs and table quirks.
        assert_eq!(vk_by_key_name("Enter"), 13);
        assert_eq!(vk_by_key_name("Return"), 13);
        assert_eq!(key_name_by_vk(13), "Enter");
        assert_eq!(vk_by_key_name("Prior"), 33);
        assert_eq!(vk_by_key_name("PageUP"), 33);
        assert_eq!(key_name_by_vk(33), "PageUP");
        assert_eq!(vk_by_key_name("Next"), 34);
        assert_eq!(key_name_by_vk(34), "PageDOWN");
        // Unknown names -> 0; unknown vks -> KeyCode<n> -> n.
        assert_eq!(vk_by_key_name("Bogus"), 0);
        assert_eq!(key_name_by_vk(200), "KeyCode200");
        assert_eq!(vk_by_key_name("KeyCode200"), 200);
    }

    // ---- DIB stride/pixel conversion odd widths (screen_iface) ----

    #[test]
    fn dib_stride_and_unpack_cover_odd_widths() {
        use crate::backends::screen_iface::{bgr24_dib_to_rgb24, bgr24_stride};
        // Odd widths pad each row to a 4-byte boundary: w*3 = 15 -> 16,
        // w*3 = 21 -> 24, w*3 = 27 -> 28.
        for (w, stride) in [(5i32, 16i32), (7, 24), (9, 28)] {
            assert_eq!(bgr24_stride(w), stride, "width {w}");
            // Build a w*h= w*1 BGR buffer + pad, verify unpack.
            let mut dib = vec![0u8; stride as usize];
            for x in 0..w as usize {
                dib[x * 3] = 10;
                dib[x * 3 + 1] = 20;
                dib[x * 3 + 2] = 30;
            }
            let rgb = bgr24_dib_to_rgb24(&dib, w, 1).unwrap();
            assert_eq!(rgb.len(), w as usize * 3);
            for px in rgb.chunks_exact(3) {
                assert_eq!(px, [30, 20, 10]); // BGR -> RGB
            }
        }
        // Width 1 is the maximal-padding case (3 -> 4).
        assert_eq!(bgr24_stride(1), 4);
    }

    // ---- window state mapping (window.rs) ----

    #[test]
    fn show_cmd_maps_to_form_window_state_verbatim() {
        // the specification GetWindowState: showCmd 3->Maximized(2),
        // 2->Minimized(1), else Normal(0). NOT IsIconic/IsZoomed.
        assert_eq!(show_cmd_to_window_state(3), 2);
        assert_eq!(show_cmd_to_window_state(2), 1);
        for cmd in [0u32, 1, 4, 5, u32::MAX] {
            assert_eq!(show_cmd_to_window_state(cmd), 0, "showCmd {cmd}");
        }
    }

    #[test]
    fn window_state_maps_to_show_window_command() {
        // SetWindowRectByTitle: specified codes 2=Max, 1=Min, else Normal.
        assert_eq!(window_state_show_cmd(2), SW_SHOWMAXIMIZED);
        assert_eq!(window_state_show_cmd(1), SW_SHOWMINIMIZED);
        for state in [0i32, 3, -1, i32::MIN] {
            assert_eq!(window_state_show_cmd(state), SW_SHOWNORMAL, "state {state}");
        }
        // SW_* values match winuser.h.
        assert_eq!(
            (SW_SHOWNORMAL, SW_SHOWMINIMIZED, SW_SHOWMAXIMIZED),
            (1, 2, 3)
        );
    }

    // ---- shutdown / shell / rasdlg decisions (mod.rs) ----

    #[test]
    fn shutdown_exit_flags_match_do_exit_win() {
        // ShutdownCommand.DoExitWin: 0=LogOff, 2=Reboot, else ShutDown.
        assert_eq!(shutdown_exit_flags(0), EWX_LOGOFF);
        assert_eq!(shutdown_exit_flags(0), 0x0000_0000);
        assert_eq!(shutdown_exit_flags(2), EWX_REBOOT | EWX_FORCE);
        assert_eq!(shutdown_exit_flags(2), 0x0000_0006);
        for code in [1i32, 3, 4, -1, i32::MAX] {
            assert_eq!(
                shutdown_exit_flags(code),
                EWX_SHUTDOWN | EWX_FORCE,
                "code {code}"
            );
        }
        assert_eq!(shutdown_exit_flags(1), 0x0000_0005);
    }

    #[test]
    fn open_file_verb_is_runas_only_for_admin() {
        // Non-admin leaves Verb empty -> lpVerb NULL (default verb), NOT
        // the literal "open".
        assert_eq!(open_file_verb(false), None);
        assert_eq!(open_file_verb(true), Some("runas"));
    }

    #[test]
    fn shell_execute_result_treats_32_and_below_as_failure() {
        // SE_ERR_* codes: 0 out of memory, 2 file not found,
        // 5 access denied (declined UAC), 31 no association,
        // 32 DLL not found — all failures, code kept in the message.
        for rc in [0isize, 2, 5, 31, 32, -1] {
            let err = shell_execute_result(rc).unwrap_err();
            assert!(err.contains(&rc.to_string()), "{err}");
        }
        // Above 32 is the instance handle: success.
        assert!(shell_execute_result(33).is_ok());
        assert!(shell_execute_result(isize::MAX).is_ok());
    }

    #[test]
    fn open_file_failure_warning_names_target_and_error() {
        assert_eq!(
            open_file_failure_warning(r"C:\missing\app.exe", "ShellExecute failed (2)"),
            r"could not open C:\missing\app.exe: ShellExecute failed (2)"
        );
    }

    #[test]
    fn shutdown_and_lock_failure_warnings_name_the_refused_action() {
        // Host codes 0/2/else map to log off / restart / shut down,
        // the same arms `shutdown_exit_flags` encodes.
        assert_eq!(
            shutdown_failure_warning(0, "Access is denied. (0x80070005)"),
            "could not log off: Access is denied. (0x80070005) — playback continues"
        );
        assert_eq!(
            shutdown_failure_warning(2, "Access is denied. (0x80070005)"),
            "could not restart: Access is denied. (0x80070005) — playback continues"
        );
        assert_eq!(
            shutdown_failure_warning(1, "Access is denied. (0x80070005)"),
            "could not shut down: Access is denied. (0x80070005) — playback continues"
        );
        assert_eq!(
            lock_failure_warning("Access is denied. (0x80070005)"),
            "could not lock the workstation: Access is denied. (0x80070005) — playback continues"
        );
    }

    #[test]
    fn window_op_failure_warning_names_op_title_and_detail() {
        assert_eq!(
            window_op_failure_warning("close window", "Admin Console", "Access is denied."),
            "close window \"Admin Console\" failed: Access is denied."
        );
    }

    #[test]
    fn window_enumeration_failure_is_distinct_from_not_found() {
        // CLOSE/SWITCH/MOVE: a failed EnumDesktopWindows used to be
        // discarded, so the command silently no-opped exactly like a
        // not-found title. The failure must surface as its own
        // warn-once outcome naming the op and caption, while a
        // refused op keeps its separate shape (elevated hint).
        let failure = window_op_enumeration_failure("close window", "Admin Console", 5);
        assert!(failure.is_enumeration_failure());
        assert!(
            failure.message().contains("close window"),
            "{}",
            failure.message()
        );
        assert!(
            failure.message().contains("\"Admin Console\""),
            "{}",
            failure.message()
        );
        assert!(
            failure.message().contains("code 5"),
            "{}",
            failure.message()
        );
        assert!(
            failure.message().contains("not a \"window not found\""),
            "{}",
            failure.message()
        );
        let refused =
            window_op_refused_failure("close window", "Admin Console", "Access is denied.");
        assert!(!refused.is_enumeration_failure());
        assert_eq!(
            refused.message(),
            "close window \"Admin Console\" failed: Access is denied."
        );
    }

    #[test]
    fn window_lookup_and_list_enumeration_failures_name_the_search() {
        // IF WINDOW EXISTS / WAIT FOR WINDOW keep the throw (command
        // error, not false-forever) but the message must name the
        // searched caption instead of the bare Win32 code.
        let msg = window_lookup_enumeration_failure("Admin Console", 5);
        assert!(msg.contains("\"Admin Console\""), "{msg}");
        assert!(
            msg.contains("EnumDesktopWindows failed with code 5"),
            "{msg}"
        );
        assert!(msg.contains("not a \"window not found\""), "{msg}");
        // The picker list degrades to (partial) titles plus a
        // warn-once key, not a silently empty combo.
        let (key, msg) = window_list_enumeration_failure(5);
        assert_eq!(key, "windows-window-list-unavailable");
        assert!(msg.contains("window-picker"), "{msg}");
        assert!(msg.contains("code 5"), "{msg}");
    }

    #[test]
    fn process_enumeration_failure_names_the_searched_process() {
        // IF PROCESS EXISTS / WAIT FOR PROCESS keep the throw, but
        // a bare Toolhelp32 stage error does not say which process
        // was being looked up.
        let msg = process_enumeration_failure(
            Some("notepad"),
            "CreateToolhelp32Snapshot failed: Error(5)",
        );
        assert!(msg.contains("\"notepad\""), "{msg}");
        assert!(msg.contains("CreateToolhelp32Snapshot"), "{msg}");
        assert!(msg.contains("not a \"process not found\""), "{msg}");
        // The process-picker list warns once instead of panicking
        // out of the UI thread or showing a silently empty combo.
        let (key, msg) = process_list_enumeration_failure("Process32FirstW failed: Error(5)");
        assert_eq!(key, "windows-process-list-unavailable");
        assert!(msg.contains("process-picker"), "{msg}");
        assert!(msg.contains("Process32FirstW"), "{msg}");
    }

    #[test]
    fn checked_playback_enumeration_failure_is_not_invalid_pattern() {
        // Enumeration failure: panics naming the searched process,
        // never the `None` the command layer reports as an invalid
        // regular expression and never a silent not-found.
        let result = std::panic::catch_unwind(|| {
            process_exists_checked_playback(
                Vec::new(),
                Some("CreateToolhelp32Snapshot failed: Error(5)".to_string()),
                "notepad",
                true,
                None,
                None,
            )
        });
        let payload = result.expect_err("enumeration failure must not return");
        let msg = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(msg.contains("\"notepad\""), "{msg}");
        assert!(msg.contains("CreateToolhelp32Snapshot"), "{msg}");
        assert!(msg.contains("not a \"process not found\""), "{msg}");
        // `None` stays reserved for the pattern; a valid pattern
        // matching nothing is `Some(false)`, a match `Some(true)`.
        let names = || vec!["notepad".to_string()];
        assert_eq!(
            process_exists_checked_playback(names(), None, "([", true, None, None),
            None
        );
        assert_eq!(
            process_exists_checked_playback(names(), None, "calc", false, None, None),
            Some(false)
        );
        assert_eq!(
            process_exists_checked_playback(names(), None, "notepad", false, None, None),
            Some(true)
        );
    }

    /// WAIT FOR PROCESS polls the unchecked form: a stop
    /// landing during the enumeration/candidate scan abandons
    /// the poll with no verdict — neither the
    /// enumeration-failure panic nor the partway-match
    /// warning fires for the abort, like the checked form.
    #[test]
    fn unchecked_stoppable_abandons_without_panic_or_warning() {
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        assert!(!process_exists_from_enumeration_stoppable(
            Vec::new(),
            Some("CreateToolhelp32Snapshot failed: Error(5)".to_string()),
            "notepad",
            false,
            Some(&sink),
            None,
            &|| true,
        ));
        assert!(!process_exists_from_enumeration_stoppable(
            vec!["notepad".to_string()],
            Some("CreateToolhelp32Snapshot failed: Error(5)".to_string()),
            "notepad",
            false,
            Some(&sink),
            None,
            &|| true,
        ));
        assert!(warnings.borrow().is_empty(), "{:?}", warnings.borrow());
        assert!(process_exists_from_enumeration_stoppable(
            vec!["notepad".to_string()],
            None,
            "notepad",
            false,
            Some(&sink),
            None,
            &|| false,
        ));
    }

    #[test]
    fn checked_playback_stoppable_abandons_without_panic_or_warning() {
        // A stop landing during the enumeration/candidate scan
        // abandons the IF PROCESS EXISTS check: no verdict, and
        // neither the enumeration-failure panic nor the
        // partway-match warning fires for the abort.
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        // Total enumeration failure + stopped: Some(false), no panic.
        assert_eq!(
            process_exists_checked_playback_stoppable(
                Vec::new(),
                Some("CreateToolhelp32Snapshot failed: Error(5)".to_string()),
                "notepad",
                false,
                Some(&sink),
                None,
                &|| true,
            ),
            Some(false)
        );
        // Match collected before a partway failure + stopped:
        // no verdict and no partway warning.
        assert_eq!(
            process_exists_checked_playback_stoppable(
                vec!["notepad".to_string()],
                Some("Process32NextW failed: Error(5)".to_string()),
                "notepad",
                false,
                Some(&sink),
                None,
                &|| true,
            ),
            Some(false)
        );
        assert!(warnings.borrow().is_empty(), "{:?}", warnings.borrow());
        // Unstopped, the same inputs keep their verdicts.
        assert_eq!(
            process_exists_checked_playback_stoppable(
                vec!["notepad".to_string()],
                None,
                "notepad",
                false,
                Some(&sink),
                None,
                &|| false,
            ),
            Some(true)
        );
    }

    #[test]
    fn partial_window_enumeration_match_warns_and_still_counts() {
        // A match collected before EnumDesktopWindows failed partway
        // is still acted on, but not silently: a later matching
        // window may have been missed (last match wins), so the
        // user gets a warn-once naming the caption.
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        assert!(window_exists_from_enumeration(
            true,
            Some(5),
            "Admin Console",
            Some(&sink),
            None
        ));
        {
            let seen = warnings.borrow();
            assert_eq!(seen.len(), 1, "warnings: {seen:?}");
            assert_eq!(seen[0].0, "windows-window-partial-enumeration");
            assert!(seen[0].1.contains("\"Admin Console\""), "{}", seen[0].1);
            assert!(seen[0].1.contains("code 5"), "{}", seen[0].1);
            assert!(seen[0].1.contains("partway"), "{}", seen[0].1);
        }
        // Clean enumeration: no warning either way.
        assert!(window_exists_from_enumeration(
            true,
            None,
            "Admin Console",
            Some(&sink),
            None
        ));
        assert!(!window_exists_from_enumeration(
            false,
            None,
            "Admin Console",
            Some(&sink),
            None
        ));
        assert_eq!(warnings.borrow().len(), 1);
        // No match plus a partway failure: still the lookup throw
        // naming the caption, never a silent not-found.
        let result = std::panic::catch_unwind(|| {
            window_exists_from_enumeration(false, Some(5), "Admin Console", None, None)
        });
        assert!(result.is_err());
        // CLOSE/SWITCH/MOVE on a pre-failure match: enumeration
        // failure shape (no elevation hint), naming op and caption,
        // saying the op ran on the match already found.
        let failure = window_op_partial_enumeration_failure("close window", "Admin Console", 5);
        assert!(failure.is_enumeration_failure());
        assert!(
            failure.message().contains("close window"),
            "{}",
            failure.message()
        );
        assert!(
            failure.message().contains("\"Admin Console\""),
            "{}",
            failure.message()
        );
        assert!(
            failure.message().contains("partway"),
            "{}",
            failure.message()
        );
        assert!(
            failure.message().contains("already found"),
            "{}",
            failure.message()
        );
        // A refusal on that same match keeps the refusal shape and
        // still carries the partial-enumeration note.
        let combined = window_op_failure_with_partial(
            window_op_refused_failure("close window", "Admin Console", "Access is denied."),
            Some(failure),
        );
        assert!(!combined.is_enumeration_failure());
        assert!(
            combined.message().contains("Access is denied."),
            "{}",
            combined.message()
        );
        assert!(
            combined.message().contains("partway"),
            "{}",
            combined.message()
        );
    }

    #[test]
    fn partial_process_enumeration_match_warns_and_still_counts() {
        // A match collected before the Toolhelp32 walk failed
        // partway proves existence, so every lookup shape returns
        // it — with a warn-once naming the searched process instead
        // of silently (or, previously, discarding the match).
        let detail = || Some("Process32NextW failed: Error(5)".to_string());
        let names = || vec!["notepad".to_string()];
        for shape in 0..3 {
            let warnings = std::cell::RefCell::new(Vec::new());
            let sink = |key: &str, msg: String| {
                warnings.borrow_mut().push((key.to_string(), msg));
            };
            let found = match shape {
                0 => process_exists_from_enumeration(
                    names(),
                    detail(),
                    "notepad",
                    false,
                    Some(&sink),
                    None,
                ),
                1 => process_exists_checked_from_enumeration(
                    names(),
                    detail(),
                    "notepad",
                    false,
                    Some(&sink),
                    None,
                )
                .expect("checked match"),
                _ => process_exists_checked_playback(
                    names(),
                    detail(),
                    "notepad",
                    false,
                    Some(&sink),
                    None,
                )
                .expect("playback match"),
            };
            assert!(found, "shape {shape}");
            let seen = warnings.borrow();
            assert_eq!(seen.len(), 1, "shape {shape}: {seen:?}");
            assert_eq!(seen[0].0, "windows-process-partial-enumeration");
            assert!(seen[0].1.contains("\"notepad\""), "{}", seen[0].1);
            assert!(seen[0].1.contains("Process32NextW"), "{}", seen[0].1);
            assert!(seen[0].1.contains("partway"), "{}", seen[0].1);
        }
        // No match on a partial scan is not a trusted not-found:
        // unchecked/playback panic naming the process, the Test
        // variant is could-not-determine.
        assert!(std::panic::catch_unwind(|| {
            process_exists_from_enumeration(names(), detail(), "calc", false, None, None)
        })
        .is_err());
        assert!(std::panic::catch_unwind(|| {
            process_exists_checked_playback(names(), detail(), "calc", false, None, None)
        })
        .is_err());
        assert_eq!(
            process_exists_checked_from_enumeration(names(), detail(), "calc", false, None, None),
            None
        );
        // Invalid pattern on a partial scan stays the pattern
        // outcome for the checked shapes (None), and a total
        // failure (no names at all) stays the enumeration throw,
        // never the invalid-pattern None.
        assert_eq!(
            process_exists_checked_playback(names(), detail(), "([", true, None, None),
            None
        );
        assert!(std::panic::catch_unwind(|| {
            process_exists_checked_playback(Vec::new(), detail(), "([", true, None, None)
        })
        .is_err());
        // Clean scan: match and not-found with no warning.
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        assert!(process_exists_from_enumeration(
            names(),
            None,
            "notepad",
            false,
            Some(&sink),
            None
        ));
        assert!(!process_exists_from_enumeration(
            names(),
            None,
            "calc",
            false,
            Some(&sink),
            None
        ));
        assert!(warnings.borrow().is_empty());
        // Picker list keeps the partial names: the warning says
        // the list may be incomplete, not that it stays empty.
        let (_, msg) = process_list_enumeration_failure("Process32NextW failed: Error(5)");
        assert!(msg.contains("may be incomplete"), "{msg}");
    }

    #[test]
    fn partial_enumeration_warnings_rearm_after_clean_enumeration() {
        // Warn-once is per failure episode, not per process: a
        // partial enumeration warns, repeats (WAIT polls) stay
        // deduplicated, a clean enumeration re-arms, and the next
        // partial enumeration warns again as a new occurrence —
        // the same forget-on-recovery pattern as the picker-list
        // and window-op warnings. Simulated through the real
        // host gate the GUI sink claims in.
        use crate::host::{WarningClaim, WarningGate};
        let gate = std::cell::RefCell::new(WarningGate::default());
        let claims = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            let claim = gate.borrow_mut().claim(key, &msg);
            claims.borrow_mut().push(claim);
        };
        let rearm = |key: &str| gate.borrow_mut().forget_key(key);

        // Window leg: partial warns once, the WAIT-poll repeat is
        // a duplicate, a different caption is its own warning.
        for title in ["Admin Console", "Admin Console", "Other Window"] {
            assert!(window_exists_from_enumeration(
                true,
                Some(5),
                title,
                Some(&sink),
                Some(&rearm),
            ));
        }
        assert_eq!(
            *claims.borrow(),
            vec![
                WarningClaim::Show { occurrence: 1 },
                WarningClaim::Duplicate,
                WarningClaim::Show { occurrence: 1 },
            ]
        );
        // A clean enumeration (match or not) ends the episode:
        // the same partial failure warns again, occurrence 2.
        assert!(!window_exists_from_enumeration(
            false,
            None,
            "Admin Console",
            Some(&sink),
            Some(&rearm),
        ));
        assert!(window_exists_from_enumeration(
            true,
            Some(5),
            "Admin Console",
            Some(&sink),
            Some(&rearm),
        ));
        assert_eq!(
            claims.borrow().last(),
            Some(&WarningClaim::Show { occurrence: 2 })
        );

        // Process leg: the three lookup shapes share one key, so
        // a clean scan through any shape re-arms the warning the
        // others claimed.
        claims.borrow_mut().clear();
        let detail = || Some("Process32NextW failed: Error(5)".to_string());
        let names = || vec!["notepad".to_string()];
        assert!(process_exists_from_enumeration(
            names(),
            detail(),
            "notepad",
            false,
            Some(&sink),
            Some(&rearm),
        ));
        assert_eq!(
            process_exists_checked_playback(
                names(),
                detail(),
                "notepad",
                false,
                Some(&sink),
                Some(&rearm),
            ),
            Some(true)
        );
        assert_eq!(
            *claims.borrow(),
            vec![
                WarningClaim::Show { occurrence: 1 },
                WarningClaim::Duplicate,
            ]
        );
        assert_eq!(
            process_exists_checked_from_enumeration(
                names(),
                None,
                "notepad",
                false,
                Some(&sink),
                Some(&rearm),
            ),
            Some(true)
        );
        assert!(process_exists_from_enumeration(
            names(),
            detail(),
            "notepad",
            false,
            Some(&sink),
            Some(&rearm),
        ));
        assert_eq!(
            claims.borrow().last(),
            Some(&WarningClaim::Show { occurrence: 2 })
        );
    }

    #[test]
    fn clean_enumeration_rearms_picker_and_playback_warning_keys() {
        // Picker and playback enumerate the same desktop windows
        // / process list under different warn-once keys. A clean
        // scan on either surface ends the episode for both:
        // re-arming only the picker's own key left the playback
        // key latched, so the next playback failure after a
        // clean picker scan stayed silent (and vice versa).
        use crate::host::{WarningClaim, WarningGate};
        // The families cover every enumeration-failure key the
        // warning builders emit, and no refusal key.
        for key in [
            window_list_enumeration_failure(5).0,
            WINDOW_PARTIAL_ENUMERATION_KEY,
            "windows-window-enumeration-unavailable",
            "windows-window-info-unavailable",
        ] {
            assert!(WINDOW_ENUMERATION_WARNING_KEYS.contains(&key), "{key}");
        }
        assert!(!WINDOW_ENUMERATION_WARNING_KEYS.contains(&"windows-window-ops"));
        for key in [
            process_list_enumeration_failure("detail").0,
            PROCESS_PARTIAL_ENUMERATION_KEY,
        ] {
            assert!(PROCESS_ENUMERATION_WARNING_KEYS.contains(&key), "{key}");
        }
        // Gate sequence: both surfaces warn, a clean scan
        // re-arms the family, both warn again as occurrence 2.
        for family in [
            &WINDOW_ENUMERATION_WARNING_KEYS[..],
            &PROCESS_ENUMERATION_WARNING_KEYS[..],
        ] {
            let mut gate = WarningGate::default();
            for key in family {
                assert_eq!(
                    gate.claim(key, "failed"),
                    WarningClaim::Show { occurrence: 1 }
                );
                assert_eq!(gate.claim(key, "failed"), WarningClaim::Duplicate);
            }
            for key in family {
                gate.forget_key(key);
            }
            for key in family {
                assert_eq!(
                    gate.claim(key, "failed"),
                    WarningClaim::Show { occurrence: 2 }
                );
            }
        }
    }

    #[test]
    fn partial_enumeration_stderr_log_rearms_by_key() {
        // The headless/Test stderr dedup slot: repeats stay
        // silent, forgetting a different key does not re-arm, and
        // forgetting the warning's own key (what a clean
        // enumeration does) makes the next partial failure log
        // again instead of staying suppressed for the process.
        let logged = std::sync::Mutex::new(std::collections::HashSet::new());
        let (key, msg) = window_match_partial_enumeration_warning("Admin Console", 5);
        assert!(warn_partial_enumeration_into(&logged, key, &msg));
        assert!(!warn_partial_enumeration_into(&logged, key, &msg));
        forget_partial_enumeration_warning_into(&logged, PROCESS_PARTIAL_ENUMERATION_KEY);
        assert!(!warn_partial_enumeration_into(&logged, key, &msg));
        forget_partial_enumeration_warning_into(&logged, key);
        assert!(warn_partial_enumeration_into(&logged, key, &msg));
    }

    #[test]
    fn execution_state_set_ok_rejects_zero_previous_state() {
        // 0 is the documented failure return.
        assert!(!execution_state_set_ok(0));
        // ES_CONTINUOUS alone (thread never set anything) and the
        // keep-awake combo are real previous states: success.
        assert!(execution_state_set_ok(0x8000_0000));
        assert!(execution_state_set_ok(
            0x8000_0000 | 0x0000_0001 | 0x0000_0002
        ));
    }

    #[test]
    fn idc_wait_resource_is_makeintresource_32514() {
        assert_eq!(IDC_WAIT_RESOURCE, 32514);
    }

    #[test]
    fn ras_entry_buffer_is_utf16_nul_padded_to_4096() {
        let buf = ras_entry_utf16_buffer("My VPN");
        assert_eq!(buf.len(), RAS_ENTRY_BUFFER_UNITS);
        // Name + NUL + zero padding.
        let name: Vec<u16> = "My VPN".encode_utf16().collect();
        assert_eq!(&buf[..name.len()], &name[..]);
        assert_eq!(buf[name.len()], 0);
        assert!(buf[name.len() + 1..].iter().all(|&u| u == 0));
        // Non-ASCII entry names survive as UTF-16 (CharSet.Auto = W).
        let uni = ras_entry_utf16_buffer("VPN-Ω");
        assert_eq!(uni[4], 'Ω' as u16);
        // An over-long name IS truncated to 4096 units — `resize`
        // shrinks too, matching the specified behaviour verbatim (NUL may be cut).
        let long = "x".repeat(RAS_ENTRY_BUFFER_UNITS + 10);
        let buf = ras_entry_utf16_buffer(&long);
        assert_eq!(buf.len(), RAS_ENTRY_BUFFER_UNITS);
        assert!(buf.iter().all(|&u| u == b'x' as u16));
    }

    #[test]
    fn ras_dial_false_is_a_failure_not_silent_success() {
        // TRUE = connection established.
        assert!(ras_dial_result(true, 0, "Office VPN").is_ok());
        // FALSE + dwError = dial/auth failure, code surfaced.
        let err = ras_dial_result(false, 691, "Office VPN").unwrap_err();
        assert!(err.contains("Office VPN"), "{err}");
        assert!(err.contains("691"), "{err}");
        // FALSE + dwError 0 = user cancelled the dial dialog; the
        // macro must not proceed as if the VPN were up.
        let err = ras_dial_result(false, 0, "Office VPN").unwrap_err();
        assert!(err.contains("did not establish"), "{err}");
    }

    #[test]
    fn ras_dial_load_failures_name_the_entry() {
        // The DLL-load / export-missing errors used to surface bare
        // ("rasdlg.dll not found ...", "RasDialDlgW export not
        // found ..."), identifying none of a macro's several
        // DIAL-UP/VPN commands — unlike the dial-result errors
        // above and the Linux/macOS activation failures, which name
        // the connection. Keep the loader detail after the entry.
        let err = ras_dll_load_failure("Office VPN", 126);
        assert!(err.contains("Office VPN"), "{err}");
        assert!(err.contains("rasdlg.dll"), "{err}");
        assert!(err.contains("126"), "{err}");
        let err = ras_export_missing_failure("Office VPN");
        assert!(err.contains("Office VPN"), "{err}");
        assert!(err.contains("RasDialDlgW"), "{err}");
    }

    // ---- szExeFile decode (process.rs) ----

    #[test]
    fn sz_exe_file_decodes_nul_terminated_and_strips_extension() {
        // "notepad.exe" + NUL + padding like PROCESSENTRY32W.szExeFile.
        let mut units: Vec<u16> = "notepad.exe".encode_utf16().collect();
        units.push(0);
        units.extend(std::iter::repeat(0).take(260 - units.len()));
        assert_eq!(
            process_name_from_sz_exe_file(&units).as_deref(),
            Some("notepad")
        );
        // No NUL at all -> whole slice is the name.
        let raw: Vec<u16> = "calc".encode_utf16().collect();
        assert_eq!(process_name_from_sz_exe_file(&raw).as_deref(), Some("calc"));
        // .NET strips the LAST extension of any kind, not just .exe.
        let dotnet: Vec<u16> = "foo.com".encode_utf16().collect();
        assert_eq!(
            process_name_from_sz_exe_file(&dotnet).as_deref(),
            Some("foo")
        );
        // Empty szExeFile (synthesized System/Idle) -> dropped.
        assert_eq!(process_name_from_sz_exe_file(&[]), None);
        let zeros = [0u16; 4];
        assert_eq!(process_name_from_sz_exe_file(&zeros), None);
        // A name that is ONLY an extension (".hidden") -> empty base -> None.
        let hidden: Vec<u16> = ".hidden".encode_utf16().collect();
        assert_eq!(process_name_from_sz_exe_file(&hidden), None);
        // Trailing dot is not an extension ("foo." keeps its dot).
        let trail: Vec<u16> = "foo.".encode_utf16().collect();
        assert_eq!(
            process_name_from_sz_exe_file(&trail).as_deref(),
            Some("foo.")
        );
    }

    // ---- recorder dispatch decisions (recorder.rs) ----

    #[test]
    fn recorded_key_dispatch_maps_up_and_sys() {
        let d = recorded_key_dispatch(0x41, false, false);
        assert_eq!(d.vk, 0x41);
        assert_eq!(d.event, KeyboardEventType::KeyDown);
        assert!(!d.sys);
        let up = recorded_key_dispatch(0x41, true, false);
        assert_eq!(up.event, KeyboardEventType::KeyUp);
        // WM_SYSKEY* routes to on_sys_key_event_at regardless of up/down.
        for up in [false, true] {
            let sys = recorded_key_dispatch(0x12, up, true);
            assert!(sys.sys);
            assert_eq!(
                sys.event,
                if up {
                    KeyboardEventType::KeyUp
                } else {
                    KeyboardEventType::KeyDown
                }
            );
        }
        // vk is passed through as i32 verbatim (u32 -> i32 cast like the specified).
        assert_eq!(recorded_key_dispatch(0xFFFF_FFFF, false, false).vk, -1);
    }

    #[test]
    fn recorded_wheel_scroll_uses_windows_notch_constants() {
        let s = recorded_wheel_scroll(MouseEventCodes::Wheel, -119);
        assert_eq!(s.code, MouseEventCodes::Wheel);
        assert_eq!(s.raw_delta, -119);
        assert_eq!(s.units_per_notch, crate::recording::WINDOWS_WHEEL_DELTA);
        assert_eq!(s.units_per_notch, 120);
        // Windows records coords — never the macOS UseCurrentPosition path.
        assert!(!s.use_current_position);
        let h = recorded_wheel_scroll(MouseEventCodes::HorizontalWheel, 240);
        assert_eq!(h.code, MouseEventCodes::HorizontalWheel);
        assert_eq!(h.raw_delta, 240);
    }

    // ---- hotkey op classification (input.rs) ----

    #[test]
    fn pending_unregister_matches_chord_and_all() {
        let vk = 0x12; // VK_MENU/ALT
        let mods = HotkeyModifiers(1 | 2); // Alt|Ctrl — same bit values as MOD_*
                                           // UnregisterAll is extracted for ANY target chord.
        assert!(pending_unregister_matches(HotkeyUnregister::All, vk, mods));
        assert!(pending_unregister_matches(
            HotkeyUnregister::All,
            0x41,
            HotkeyModifiers(0)
        ));
        // Chord unregister only matches the SAME vk+mods.
        assert!(pending_unregister_matches(
            HotkeyUnregister::Chord(vk, mods),
            vk,
            mods
        ));
        assert!(!pending_unregister_matches(
            HotkeyUnregister::Chord(vk, mods),
            0x41,
            mods
        ));
        assert!(!pending_unregister_matches(
            HotkeyUnregister::Chord(vk, mods),
            vk,
            HotkeyModifiers(mods.0 | 4) // extra Shift bit -> different chord
        ));
        // Stray stored bits arm as the canonical chord, so an
        // unregister carrying them still matches the registration.
        assert!(pending_unregister_matches(
            HotkeyUnregister::Chord(vk, HotkeyModifiers(mods.0 | 0x4000)),
            vk,
            mods
        ));
        // Alias VK spellings are one effective chord: a pending
        // unregister for generic Menu clears the way for the
        // left-Menu spelling (and vice versa).
        assert!(pending_unregister_matches(
            HotkeyUnregister::Chord(0x12, mods),
            0xA4,
            mods
        ));
        assert!(pending_unregister_matches(
            HotkeyUnregister::Chord(0xA4, mods),
            0x12,
            mods
        ));
        // Register/CancelRegister/Shutdown stay queued.
        assert!(!pending_unregister_matches(
            HotkeyUnregister::NotUnregister,
            vk,
            mods
        ));
    }

    // ---- GetDIBits completeness (screen.rs) ----

    #[test]
    fn dib_getdibits_requires_full_frame() {
        // Full read -> capture proceeds.
        assert!(dib_getdibits_fully_read(100, 100));
        // Short read leaves zeroed tail -> rejected (false FIND PIXEL hits).
        assert!(!dib_getdibits_fully_read(0, 100));
        assert!(!dib_getdibits_fully_read(99, 100));
        assert!(!dib_getdibits_fully_read(-1, 100));
        // height 0 edge: GetDIBits never returns 0 lines for a 0-height
        // capture in practice (guarded upstream), but the predicate is
        // an exact equality like the specified `lines != h` check.
        assert!(dib_getdibits_fully_read(0, 0));
    }

    #[test]
    fn virtual_bounds_cover_secondary_monitors() {
        // Secondary 1920x1080 left of a 2560x1440 primary: virtual
        // origin is negative and the union extends past the primary
        // on both axes — FIND PIXEL's clamp must keep those pixels.
        assert_eq!(
            virtual_bounds_from_metrics(-1920, -200, 4480, 1640, 2560, 1440),
            (-1920, -200, 2560, 1440)
        );
        // Single monitor: virtual == primary.
        assert_eq!(
            virtual_bounds_from_metrics(0, 0, 1920, 1080, 1920, 1080),
            (0, 0, 1920, 1080)
        );
        // Empty virtual metrics fall back to the primary rect.
        assert_eq!(
            virtual_bounds_from_metrics(0, 0, 0, 0, 1920, 1080),
            (0, 0, 1920, 1080)
        );
    }
}
