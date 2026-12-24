//! Clipboard for the Windows backend — implementation of `WindowsBackend`'s
//! `ClipboardGet`/`ClipboardSet`/`ClipboardClear`/`ClipboardSnapshotAll`/
//! `ClipboardRestoreAll` (the full text-format family .NET's
//! `Clipboard.SetDataObject(string)` publishes — CF_UNICODETEXT,
//! CF_TEXT, CF_OEMTEXT, CF_LOCALE — plus an all-formats HGLOBAL
//! snapshot).

use std::time::Duration;

use windows::Win32::Foundation::{
    GetLastError, GlobalFree, SetLastError, HANDLE, HGLOBAL, WIN32_ERROR,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, GetOpenClipboardWindow, IsClipboardFormatAvailable,
    OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GLOBAL_ALLOC_FLAGS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;

use crate::backends::windows_pure::{
    clipboard_locale_payload, utf16_lossy_utf8_len_capped, CF_LOCALE, CF_OEMTEXT, CF_TEXT,
    CF_UNICODETEXT, CLIPBOARD_TEXT_FORMATS,
};
use crate::host::{ClipboardFormatsSnapshot, ClipboardTextRead};

/// `GMEM_MOVEABLE | GMEM_DDESHARE` — 0x2002, the flags the specified
/// `GlobalAlloc(8194)` used for clipboard payloads (not ZEROINIT).
const GMEM_FLAGS: u32 = 0x2002;
// GDI-handle clipboard formats skipped by the snapshot live in
// `windows_pure::CLIPBOARD_SKIPPED_FORMATS` (CF_BITMAP=2, CF_PALETTE=9,
// CF_ENHMETAFILE=14) — see `clipboard_format_is_snapshotable`.

/// `OpenClipboardSafe` — retry for ~100 ms like the specified (another process may
/// hold the clipboard briefly).
fn open_clipboard() -> bool {
    for _ in 0..10 {
        // SAFETY: NULL owner = associate with the current task.
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn close_clipboard() {
    // SAFETY: balances a successful OpenClipboard.
    unsafe {
        let _ = CloseClipboard();
    }
}

/// `ClipboardGet` — CF_UNICODETEXT as a Rust String. An empty or
/// non-text clipboard (CF_UNICODETEXT absent) reads as empty
/// text (`Some("")`), so a snapshot restores the empty state;
/// a clipboard that would not open, or whose advertised text
/// could not be fetched/locked, is a failed read (`None`) —
/// folding those into `Some("")` made a TYPE TEXT snapshot
/// silently restore "" over contents it never retained,
/// instead of warning about the loss.
pub fn clipboard_get_text() -> Option<String> {
    match clipboard_get_text_capped(usize::MAX) {
        ClipboardTextRead::Text(text) => text,
        // Unreachable: no finite text passes a usize::MAX cap.
        ClipboardTextRead::TooLarge => None,
    }
}

/// [`clipboard_get_text`] bounded to `max_bytes` of UTF-8. The
/// HGLOBAL is already resident (the clipboard owner allocated
/// it); scanning its UTF-16 units for the lossy UTF-8 length
/// rejects an oversize payload before this process allocates a
/// String for it, so a several-hundred-MB clipboard cannot OOM
/// or stall a caller that would refuse it anyway (editor paste).
pub fn clipboard_get_text_capped(max_bytes: usize) -> ClipboardTextRead {
    if !open_clipboard() {
        // Failed read, not an empty clipboard.
        return ClipboardTextRead::Text(None);
    }
    let result = (|| {
        // SAFETY: clipboard is open; handle is valid until CloseClipboard.
        let Some(handle) = unsafe { GetClipboardData(CF_UNICODETEXT) }.ok() else {
            // Format absent = empty/non-text clipboard
            // (empty-but-readable). Format advertised but the
            // fetch failed (delayed rendering whose owner is
            // gone, ...) = failed read.
            // SAFETY: plain user32 query while clipboard is open.
            return if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok() {
                ClipboardTextRead::Text(None)
            } else {
                ClipboardTextRead::Text(Some(String::new()))
            };
        };
        let hglobal = HGLOBAL(handle.0);
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return ClipboardTextRead::Text(None);
        }
        // Read UTF-16 code units up to the NUL terminator, bounded by the
        // HGLOBAL size so a non-NUL-terminated CF_UNICODETEXT can't read
        // past the allocation (compatibility guard; well-formed data always has
        // the terminator inside `GlobalSize`).
        let max_units = unsafe { GlobalSize(hglobal) } / 2;
        let mut len = 0usize;
        // SAFETY: `len < max_units` keeps the read inside the GlobalLock'ed
        // HGLOBAL (GlobalSize bytes = GlobalSize/2 UTF-16 units).
        let wide = ptr as *const u16;
        while len < max_units && unsafe { *wide.add(len) } != 0 {
            len += 1;
        }
        let units = unsafe { std::slice::from_raw_parts(ptr as *const u16, len) };
        // Cap check on the resident units, before allocating.
        if utf16_lossy_utf8_len_capped(units, max_bytes).is_none() {
            // SAFETY: balances GlobalLock.
            unsafe {
                let _ = GlobalUnlock(hglobal);
            };
            return ClipboardTextRead::TooLarge;
        }
        let text = String::from_utf16_lossy(units);
        // SAFETY: balances GlobalLock.
        unsafe {
            let _ = GlobalUnlock(hglobal);
        };
        ClipboardTextRead::Text(Some(text))
    })();
    close_clipboard();
    result
}

/// `ClipboardHelper.SetClipboardValue`'s contention gate — poll
/// `GetOpenClipboardWindow()` and give up after ~1 s (21 × 50 ms)
/// like the specified `while (open) { Sleep(50); num++; if (num > 20) return; }`
/// — which returns WITHOUT writing. That loop checks the window, sleeps,
/// then re-checks — up to 21 checks and 21 sleeps (~1050 ms) — so this
/// is a check-then-sleep loop, not a bounded `for _ in 0..20`. Returns
/// `false` when the clipboard stayed contended so the caller skips the
/// write entirely. Exposed to the engine as
/// `PlatformHost::clipboard_wait_for_free`.
pub fn wait_for_clipboard_free() -> bool {
    let mut num = 0;
    loop {
        // SAFETY: plain user32 query, no state. Error → treat as free.
        let free = unsafe { GetOpenClipboardWindow() }
            .map(|h| h.0.is_null())
            .unwrap_or(true);
        if free {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        num += 1;
        if num > 20 {
            return false;
        }
    }
}

/// `SetClipboardData` with a freshly allocated HGLOBAL payload — the
/// `GlobalAlloc`/`GlobalLock`/copy/`SetClipboardData`/free-on-failure
/// dance shared by every format `clipboard_set_text` publishes and by
/// `clipboard_restore_formats`. Returns whether the format was
/// actually published, so a snapshot restore can surface a
/// partial restore instead of passing it as a clean one (the
/// plain set path keeps ignoring per-format results, like the
/// specified behaviour).
///
/// # Safety
/// The caller must hold the clipboard open (`OpenClipboard`).
unsafe fn set_clipboard_hglobal(format: u32, data: &[u8]) -> bool {
    // `data` is always non-empty for the text formats (NUL terminator or
    // the CF_LOCALE DWORD); `max(1)` keeps GlobalAlloc(0) from failing on
    // an empty snapshot payload.
    let bytes = data.len().max(1);
    // SAFETY: plain kernel32 alloc.
    let Ok(hmem) = GlobalAlloc(GLOBAL_ALLOC_FLAGS(GMEM_FLAGS), bytes) else {
        return false;
    };
    // SAFETY: hmem is a valid HGLOBAL.
    let ptr = GlobalLock(hmem);
    if ptr.is_null() {
        // SAFETY: balances nothing (lock failed) but frees the alloc;
        // GlobalUnlock on an unlocked HGLOBAL is a harmless error.
        unsafe {
            let _ = GlobalUnlock(hmem);
            let _ = GlobalFree(Some(hmem));
        }
        return false;
    }
    // SAFETY: `bytes >= data.len()` and the HGLOBAL is `bytes` big.
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
        let _ = GlobalUnlock(hmem);
        // SetClipboardData takes ownership of the handle on success only —
        // free it ourselves on failure or it leaks.
        if SetClipboardData(format, Some(HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
            return false;
        }
    }
    true
}

/// CF_LOCALE value — the low word of the current thread's
/// `GetKeyboardLayout(0)` HKL, i.e. the active input-language id. This
/// is what user32/ole32 synthesize for clipboard text data: Wine's
/// `dlls/user32/tests/clipboard.c` asserts a synthesized CF_LOCALE
/// equals `(DWORD)GetKeyboardLayout(0) & 0xffff` ("by default CF_LOCALE
/// matches the current input language, not the default user LCID"), and
/// MSDN documents the same "current input language" behavior. For
/// primary LANGIDs this equals the LCID; for locale variants with a
/// distinct sort id (e.g. zh-Hant) it is the LANGID, matching the
/// synthesizer rather than `GetUserDefaultLCID`.
fn keyboard_layout_lcid() -> u32 {
    // SAFETY: pure query; idThread 0 = the calling thread.
    let hkl = unsafe { GetKeyboardLayout(0) };
    (hkl.0 as usize as u32) & 0xffff
}

/// `EmptyClipboard` + publish the full text-format family .NET's
/// `Clipboard.SetDataObject(string)` produces through the OLE clipboard:
/// CF_UNICODETEXT (NUL-terminated UTF-16), CF_TEXT (NUL-terminated
/// ANSI/CP_ACP), CF_OEMTEXT (NUL-terminated OEM/CP_OEMCP) and CF_LOCALE
/// (DWORD input-language id). Without CF_LOCALE/CF_OEMTEXT, consumers
/// that ask for them explicitly (legacy ANSI apps) see the format
/// missing — audit `audit/w6-windows-backend-deep.md` item 4.2 / AC29.
///
/// Returns `(empty_ok, all_published)`: `ClipboardHelper.SetClipboard`
/// ignores both (fire-and-forget); the `SetDataObject` path treats a
/// failed empty as a failed `OleSetClipboard` (retryable) and keeps
/// ignoring per-format results, while the snapshot-restore path
/// requires both, so a partial text restore warns instead of
/// passing as a clean one.
///
/// # Safety
/// The caller must hold the clipboard open (`OpenClipboard`).
unsafe fn publish_text_formats(text: &str) -> (bool, bool) {
    // SAFETY: clipboard is open for the whole block.
    unsafe {
        if EmptyClipboard().is_err() {
            return (false, false);
        }

        // Build every payload first, then emit in the canonical
        // `CLIPBOARD_TEXT_FORMATS` order (the list the unit tests pin
        // down). The codepage conversions can fail independently — a
        // `None` simply skips that format, like the specified's silent
        // marshaling gaps. Per-format `SetClipboardData` results are
        // ignored on both sides (the specified `SetClipboard` and
        // the desktop UI' OLE publish swallow them too).
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0); // NUL terminator
        let wide_bytes = std::slice::from_raw_parts(units.as_ptr() as *const u8, units.len() * 2);
        let ansi = super::ansi_c_string(text);
        let oem = super::oem_c_string(text);
        let locale = clipboard_locale_payload(keyboard_layout_lcid());

        let mut all_published = true;
        for format in CLIPBOARD_TEXT_FORMATS {
            let payload: Option<&[u8]> = match format {
                CF_UNICODETEXT => Some(wide_bytes),
                CF_TEXT => ansi.as_deref(),
                CF_OEMTEXT => oem.as_deref(),
                CF_LOCALE => Some(locale.as_slice()),
                _ => None,
            };
            // A `None` payload is a codepage conversion gap, not
            // a publish failure; only an attempted publish that
            // did not land counts against `all_published`.
            if let Some(payload) = payload {
                all_published &= set_clipboard_hglobal(format, payload);
            }
        }
        (true, all_published)
    }
}

/// `ClipboardSet` — the plain single-shot write used by the snapshot
/// restore path and other non-`SetClipboardValue` callers. Port of
/// `ClipboardHelper.SetClipboard`: open
/// once (the `open_clipboard` ~100 ms retry is the documented Open-
/// ClipboardSafe divergence, w8 F3), EmptyClipboard, publish the text
/// family, close. NO `GetOpenClipboardWindow` gate and NO write retry —
/// those belong to `SetClipboardValue` alone.
pub fn clipboard_set_text(text: &str) {
    let _ = clipboard_try_restore_text(text);
}

/// Restore attempt for `PlatformHost::clipboard_try_restore_text` —
/// the plain set above with its result surfaced: `false` when the
/// clipboard would not open, the empty failed, or any text
/// format could not be re-published (a partial restore), so the
/// caller can warn instead of losing the user's previous
/// contents silently. Keeps the plain set's brief open-retry
/// (no caller retry loop on this path).
pub fn clipboard_try_restore_text(text: &str) -> bool {
    if !open_clipboard() {
        return false;
    }
    // SAFETY: clipboard is open for the whole block.
    let (empty_ok, all_published) = unsafe { publish_text_formats(text) };
    close_clipboard();
    empty_ok && all_published
}

/// ONE `Clipboard.SetDataObject` attempt for `SetClipboardValue`
/// (`PlatformHost::clipboard_try_set_text`). `OleSetClipboard` fails
/// fast when it cannot open the clipboard — the 20×150 ms retry lives
/// in the caller (`clipboard::set_clipboard_value`), so this uses a
/// SINGLE `OpenClipboard` attempt, not `open_clipboard`'s inner retry.
/// `false` = the write could not be issued (open failed, or
/// `EmptyClipboard` failed — both are `OleSetClipboard` error returns
/// the desktop UI retries); `true` = published (per-format results are
/// unobservable, like the specified behaviour).
pub fn clipboard_try_set_text(text: &str) -> bool {
    // SAFETY: plain user32 call; failure just means "retry later".
    if unsafe { OpenClipboard(None) }.is_err() {
        return false;
    }
    // SAFETY: clipboard is open for the whole block.
    let (empty_ok, _all_published) = unsafe { publish_text_formats(text) };
    close_clipboard();
    empty_ok
}

/// Clear attempt for `PlatformHost::clipboard_try_clear` — open
/// (with the usual brief retry) + EmptyClipboard + close. `false`
/// when the clipboard would not open or the empty failed, so the
/// previous contents are still in place and the caller can warn
/// instead of failing silently.
pub fn clipboard_try_clear() -> bool {
    if !open_clipboard() {
        return false;
    }
    // SAFETY: clipboard is open.
    let ok = unsafe { EmptyClipboard() }.is_ok();
    close_clipboard();
    ok
}

/// Fire-and-forget clear for callers that cannot act on failure
/// (the clipboard dance overwrites right after, and its write
/// failure already warns).
pub fn clipboard_clear() {
    let _ = clipboard_try_clear();
}

/// `GetClipboardSequenceNumber` for
/// `PlatformHost::clipboard_change_counter`: the system bumps
/// it on every clipboard contents change, whoever made it and
/// whatever the formats, so the TYPE TEXT dance can tell a
/// same-text or rich-format re-copy from its own writes (it
/// re-baselines after those). No clipboard open is needed.
/// Zero is the failure return (no window-station access), so
/// it maps to `None` — no evidence — rather than a counter
/// value a later real sequence number would differ from.
pub fn clipboard_change_counter() -> Option<u64> {
    // SAFETY: plain user32 query, no pointers.
    match unsafe { GetClipboardSequenceNumber() } {
        0 => None,
        sequence => Some(u64::from(sequence)),
    }
}

/// One clipboard format payload — `(format, raw bytes)` pairs, the Rust
/// equivalent of the specified `List<ClipFormat>`.
pub type ClipboardSnapshot = Vec<(u32, Vec<u8>)>;

/// `ClipboardSnapshotAll` — enumerate every clipboard format, skipping the
/// GDI-handle formats, and copy each HGLOBAL payload. Returns an empty vec
/// when the clipboard can't be opened (C# returned an empty list, not null).
pub fn clipboard_snapshot_formats() -> ClipboardSnapshot {
    match clipboard_snapshot_formats_capped(usize::MAX) {
        ClipboardFormatsSnapshot::Snapshot(snapshot) => snapshot
            .downcast::<ClipboardSnapshot>()
            .map(|list| *list)
            .unwrap_or_default(),
        // Open failure keeps the historical empty list here; the
        // capped entry point below is what the snapshot dance
        // uses, and it reports the failure instead of letting an
        // empty snapshot masquerade as an empty clipboard whose
        // "restore" would clear the real contents.
        ClipboardFormatsSnapshot::Unsupported
        | ClipboardFormatsSnapshot::Partial
        | ClipboardFormatsSnapshot::TooLarge => ClipboardSnapshot::new(),
    }
}

/// [`clipboard_snapshot_formats`] bounded to `max_bytes` of
/// total payload. Each format's HGLOBAL size is checked against
/// the remaining budget before its bytes are copied, so a
/// clipboard holding several hundred MB (a large image, the
/// same text duplicated across formats) is refused from the
/// sizes alone instead of being duplicated into this process
/// and re-published by the restore. A single format past the
/// budget — including past `int.MaxValue`, which the uncapped
/// snapshot silently skipped before its restore then cleared
/// that format away — makes the whole snapshot
/// [`ClipboardFormatsSnapshot::TooLarge`]; the partial copy is
/// dropped. A clipboard that cannot be opened, an enumeration
/// that fails part-way, any enumerated format that cannot
/// be fetched/locked, or one whose every format was a skipped
/// GDI-handle format with nothing retained is
/// [`ClipboardFormatsSnapshot::Partial`]:
/// no partial list is retained (restoring one would silently
/// drop the missing formats), so the caller falls back to the
/// text channel and warns instead of restoring a subset — or
/// an empty list — over the real contents as if it were whole.
pub fn clipboard_snapshot_formats_capped(max_bytes: usize) -> ClipboardFormatsSnapshot {
    if !open_clipboard() {
        return ClipboardFormatsSnapshot::Partial;
    }
    let mut list = ClipboardSnapshot::new();
    let mut used = 0usize;
    let mut too_large = false;
    let mut partial = false;
    let mut saw_skipped = false;
    // SAFETY: clipboard is open for the duration of the enumeration.
    unsafe {
        let mut format = 0u32;
        loop {
            // EnumClipboardFormats returns 0 both at the end of
            // the list and on error; a cleared last-error tells
            // a clean end (ERROR_SUCCESS) from a failed
            // enumeration that would silently truncate the
            // snapshot.
            SetLastError(WIN32_ERROR(0));
            format = EnumClipboardFormats(format);
            if format == 0 {
                if GetLastError().0 != 0 {
                    partial = true;
                }
                break;
            }
            if !crate::backends::windows_pure::clipboard_format_is_snapshotable(format) {
                saw_skipped = true;
                continue;
            }
            let Ok(handle) = GetClipboardData(format) else {
                // Advertised but unfetchable (delayed rendering
                // whose owner is gone, ...): the snapshot would
                // be missing this format.
                partial = true;
                continue;
            };
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                // Not HGLOBAL-backed (e.g. owner-drawn) or the
                // lock failed: either way this format cannot be
                // copied, so the snapshot is not faithful.
                partial = true;
                continue;
            }
            let size = GlobalSize(hglobal);
            match crate::backends::windows_pure::clipboard_snapshot_budget_add(
                used, size, max_bytes,
            ) {
                Some(total) => {
                    used = total;
                    let bytes = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
                    list.push((format, bytes));
                }
                None => too_large = true,
            }
            let _ = GlobalUnlock(hglobal);
            if too_large {
                break;
            }
        }
    }
    close_clipboard();
    if too_large {
        ClipboardFormatsSnapshot::TooLarge
    } else if crate::backends::windows_pure::clipboard_snapshot_is_partial(
        partial,
        saw_skipped,
        list.len(),
    ) {
        // Drop the partial copy: only the degraded text
        // fallback (plus the warning) may restore anything.
        ClipboardFormatsSnapshot::Partial
    } else {
        ClipboardFormatsSnapshot::Snapshot(Box::new(list))
    }
}

/// `ClipboardRestoreAll` — EmptyClipboard then re-set every snapshotted
/// format from freshly allocated HGLOBALs. `false` when the
/// clipboard would not open, the empty failed (the formats are
/// still re-set best-effort in the latter case), or any format
/// could not be re-published, so the TYPE TEXT dance warns
/// about a partial restore instead of losing the missing
/// formats silently.
pub fn clipboard_restore_formats(snapshot: ClipboardSnapshot) -> bool {
    if !open_clipboard() {
        return false;
    }
    // SAFETY: clipboard is open.
    let ok = unsafe {
        let mut ok = EmptyClipboard().is_ok();
        for (format, data) in snapshot {
            // `set_clipboard_hglobal` allocates `max(1)` bytes and skips
            // the copy for empty payloads — identical to the previous
            // inline alloc/lock/copy/set/free block.
            ok &= set_clipboard_hglobal(format, &data);
        }
        ok
    };
    close_clipboard();
    ok
}
