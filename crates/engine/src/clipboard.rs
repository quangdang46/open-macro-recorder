//! Port of the specification plus the clipboard-touching command helpers
//! (`TypeTextCommand`, `TypeDateCommand`, `TypeEnvirVar`, `PasteCommand`,
//! `ClearClipboardCommand`, `SetClipboardCommand`, `IncrementClpbrdCommand`,
//! `IfClipboardCommand`). All OS calls go through `PlatformHost`; the UI-thread
//! marshalling the specified does via `IPlaybackHost.RunOnUiThread` is the host
//! implementation's concern (the trait has no way to lend `&host` into a
//! `Send` closure — `run_on_ui_thread`'s `Box<dyn FnOnce() + Send>` is
//! `'static`, so even `type_text_via_clipboard`, which does hold
//! `&mut dyn PlaybackHost`, cannot capture the borrowed `&dyn PlatformHost`
//! into a marshal closure).

use std::any::Any;
use std::time::Duration;

use crate::command::{parse_integer, parse_numeric, pause_execution};
use crate::host::{PlatformHost, PlaybackHost};
use crate::primitives::{culture_contains, ClipboardCompareType, KeyboardEventType};

/// `Clipboard.SetDataObject(value, copy, 20, 150)`:
/// the desktop UI retries the WRITE up to 20 times at 150 ms intervals (~3 s)
/// when `OleSetClipboard` fails. These constants bound that write-retry
/// loop — there is NO read-back verify anywhere in the specified behaviour.
const SET_CLIPBOARD_RETRIES: u32 = 20;
const SET_CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(150);

/// Opaque clipboard snapshot — implementation of the `object` returned by
/// `ClipboardHelper.Snapshot()`. `Formats` wraps whatever
/// `PlatformHost::clipboard_snapshot_formats` produced (the Windows backend
/// skips the handle-backed formats CF_BITMAP/CF_PALETTE/CF_ENHMETAFILE —
/// their GlobalLock fails anyway; CF_METAFILEPICT(3) is HGLOBAL-backed
/// and DOES round-trip, matching the reference behaviour which skips
/// nothing); `Text` is the text-only
/// fallback used when all-formats snapshots are unsupported.
pub enum ClipboardSnapshot {
    Formats(Box<dyn Any + Send>),
    /// `None` mirrors a null C# snapshot (`ClipboardGetText` returned null):
    /// `restore` is then a no-op, exactly like `Restore(null)`.
    Text(Option<String>),
}

/// Port of `ClipboardHelper.Snapshot()`: prefer the all-formats snapshot,
/// fall back to the current clipboard text.
pub fn snapshot_all(host: &dyn PlatformHost) -> ClipboardSnapshot {
    if let Some(snap) = host.clipboard_snapshot_formats() {
        return ClipboardSnapshot::Formats(snap);
    }
    ClipboardSnapshot::Text(host.clipboard_get_text())
}

/// Port of `ClipboardHelper.Restore()`: string snapshots go back through
/// the fallible restore write; format snapshots through the fallible
/// format restore. Returns whether the restore was issued — `false`
/// means the backend knows it did not land and the clipboard no
/// longer holds the snapshot contents, so the TYPE TEXT dance
/// surfaces a one-time warning. A null text snapshot restores
/// nothing and reports success, exactly like `Restore(null)`.
pub fn restore(snapshot: ClipboardSnapshot, host: &dyn PlatformHost) -> bool {
    match snapshot {
        ClipboardSnapshot::Formats(snap) => host.clipboard_try_restore_formats(snap),
        ClipboardSnapshot::Text(Some(text)) => host.clipboard_try_restore_text(&text),
        ClipboardSnapshot::Text(None) => true,
    }
}

/// Restore the dance's snapshot, warning once when the restore
/// write did not land: the user's previous clipboard contents are
/// then gone (the clipboard holds the typed text or the cleared
/// state), which must not happen silently. Distinct from the
/// write-failed warning — a failed write AND a failed restore
/// queue both, since they report different losses.
fn restore_or_warn(snapshot: ClipboardSnapshot, host: &dyn PlatformHost) {
    if !restore(snapshot, host) {
        host.queue_backend_warning(
            "type-text-clipboard-restore-failed",
            "TYPE TEXT could not restore the previous clipboard \
             contents, so the clipboard may no longer hold them"
                .to_string(),
        );
    }
}

/// Port of `ClipboardHelper.SetClipboardValue`
///. The C# first waits out clipboard
/// contention — the `GetOpenClipboardWindow` gate, `Thread.Sleep(50)` +
/// `DoEvents` up to 20 rounds (~1 s) — and RETURNS WITHOUT WRITING when
/// the clipboard stays busy (`num > 20 -> return`, a terminal outcome,
/// no retry). It then marshals
/// `Clipboard.SetDataObject(value, copy, 20, 150)` onto the UI thread;
/// the desktop UI retries a FAILED `OleSetClipboard` up to 20×150 ms (~3 s)
/// and returns as soon as one lands. There is NO read-back anywhere —
/// a clipboard change made by another app after a successful write is
/// never detected and never overwritten.
///
/// This implementation mirrors that two-phase shape through the host:
/// [`PlatformHost::clipboard_wait_for_free`] is the contention gate
/// (terminal give-up, exactly like the specified `return`), and
/// [`PlatformHost::clipboard_try_set_text`] is ONE `SetDataObject`
/// attempt whose `false` maps to `OleSetClipboard` failing to even
/// issue the write (clipboard would not open) — the only failure
/// the desktop UI can observe, since per-format `SetClipboardData` results
/// are ignored on both sides. A host whose set cannot fail reports
/// `true` and gets the specified fire-and-forget single write; the
/// headless default never even opens a clipboard.
///
/// Returns whether a write was actually issued. The specified
/// behaviour reports nothing (silent give-up, like its empty catch),
/// so command callers ignore this; it exists so
/// [`increment_clipboard`]'s documented "clipboard was updated"
/// result stays honest when the gate or every retry gives up and
/// the clipboard keeps its old contents.
pub fn set_clipboard_value(text: &str, host: &dyn PlatformHost) -> bool {
    set_clipboard_value_stoppable(text, host, None)
}

/// [`set_clipboard_value`] with a playback stop flag: the contention
/// gate and the write retries can together block for ~4 s, and an
/// abort landing in that window must not still write the clipboard
/// (the TYPE TEXT dance would then paste after the user stopped
/// playback). The gate call itself is one host call and cannot be
/// interrupted, so the flag is checked around it and between retries.
pub(crate) fn set_clipboard_value_stoppable(
    text: &str,
    host: &dyn PlatformHost,
    playback: Option<&dyn PlaybackHost>,
) -> bool {
    let stopped = || playback.is_some_and(|p| p.is_stopped());
    if stopped() {
        return false;
    }
    // the specification — ~1 s contention gate; a clipboard
    // that stays open is left untouched and the function returns.
    if !host.clipboard_wait_for_free() {
        return false;
    }
    if stopped() {
        return false;
    }
    // the specification — `SetDataObject(value, copy, 20, 150)`:
    // initial attempt, then up to 20 write retries at 150 ms, stopping
    // at the first success. No read-back, no verify poll.
    if host.clipboard_try_set_text(text) {
        return true;
    }
    for _ in 0..SET_CLIPBOARD_RETRIES {
        pause_execution(SET_CLIPBOARD_RETRY_DELAY.as_millis() as i32, 0, playback);
        if stopped() {
            return false;
        }
        if host.clipboard_try_set_text(text) {
            return true;
        }
    }
    // the desktop UI returns after the last retry regardless of outcome — the
    // port does the same (silent give-up, like the specified's empty catch).
    false
}

/// Modifier family of a VK (generic and left/right spellings of
/// one physical modifier), for deciding how the paste chord
/// interacts with modifiers the macro already holds.
fn modifier_family(vk: i32) -> Option<u8> {
    Some(match vk {
        16 | 160 | 161 => 0, // Shift
        17 | 162 | 163 => 1, // Control
        18 | 164 | 165 => 2, // Alt (Menu)
        91 | 92 => 3,        // Win / Command
        _ => return None,
    })
}

/// Port of `MacroCommand.SendControlV` for callers that don't have a
/// `CommandContext` — same modifier/'V' sequence with 100ms gaps. The
/// modifier VK comes from `host.shortcut_modifier_vk()` (VK_LCONTROL on
/// Windows, VK_LWIN/Command on macOS). Events go through
/// `host.send_keybd_event` — the `keybd_event` port (forced EXTENDEDKEY,
/// scan 0) — matching the specified `WinApi.keybd_event` calls.
/// Releases the paste chord's keys on drop unless disarmed. A host
/// call panicking mid-chord (backend fault) used to unwind straight
/// past the KeyUps, leaving the modifier — and possibly 'V' — held
/// system-wide while playback continued with the next command. The
/// registry notes go out BEFORE each KeyDown injection for the same
/// reason: a panic after the key physically went down but before
/// the note would leave it untracked, while a phantom registry entry
/// for a key that never went down only costs a harmless extra KeyUp
/// from the stop cleanup.
struct PasteChordGuard<'a> {
    host: &'a dyn PlatformHost,
    playback: &'a mut dyn PlaybackHost,
    mod_vk: i32,
    mod_down: bool,
    v_down: bool,
    /// Macro-held keys released for the chord (interfering
    /// modifiers and 'V' itself), in press order, still to be
    /// re-pressed once the chord is done.
    suspended: Vec<i32>,
}

impl PasteChordGuard<'_> {
    fn press(&mut self, vk: i32) {
        self.playback
            .note_injected_key(vk, KeyboardEventType::KeyDown);
        if vk == 0x56 {
            self.v_down = true;
        } else {
            self.mod_down = true;
        }
        self.host.send_keybd_event(vk, KeyboardEventType::KeyDown);
        // Re-note after the injection: a stop landing between the
        // first note and the injection drains the registry and
        // releases before the key physically goes down, so without
        // this the down lands past the cleanup untracked (the
        // registry dedups, so the repeat is free normally).
        self.playback
            .note_injected_key(vk, KeyboardEventType::KeyDown);
    }
    fn release(&mut self, vk: i32) {
        // The down flag clears only after the KeyUp lands: if the
        // injection itself panics, the drop path retries the release
        // once (contained there) and the registry entry stays until
        // a release succeeds. A checked failure is the same state
        // without the panic: keep flag and entry so the drop path
        // (or the stop cleanup) retries instead of believing the
        // chord key was let go.
        if !self
            .host
            .send_keybd_event_checked(vk, KeyboardEventType::KeyUp)
        {
            return;
        }
        self.playback
            .note_injected_key(vk, KeyboardEventType::KeyUp);
        if vk == 0x56 {
            self.v_down = false;
        } else {
            self.mod_down = false;
        }
    }
    /// Release macro-held keys that would change the chord's
    /// meaning (a held Shift/Alt turns Ctrl+V into Ctrl+Shift+V /
    /// Ctrl+Alt+V — paste-special or nothing in many apps — and a
    /// held 'V' would be released by the chord's own KeyUp).
    /// Released in reverse press order through `send_key`, the
    /// path that pressed them, and remembered for
    /// [`restore_suspended`](Self::restore_suspended) so the
    /// macro's chord state survives the paste.
    fn suspend(&mut self, keys: &[i32]) {
        for &vk in keys.iter().rev() {
            // A checked failure leaves the key physically held:
            // keep its registry entry and do not mark it
            // suspended (there is nothing to re-press — it never
            // went up), so the macro's chord state and the stop
            // cleanup still see it held.
            if self.host.send_key_checked(vk, KeyboardEventType::KeyUp) {
                self.playback
                    .note_injected_key(vk, KeyboardEventType::KeyUp);
                self.suspended.insert(0, vk);
            }
        }
    }
    /// Re-press the suspended keys in press order. A panic leaves
    /// the not-yet-restored tail in `suspended` for the drop path.
    fn restore_suspended(&mut self) {
        while let Some(&vk) = self.suspended.first() {
            self.playback
                .note_injected_key(vk, KeyboardEventType::KeyDown);
            self.host.send_key(vk, KeyboardEventType::KeyDown);
            // Re-note after the injection, like `press`: a stop
            // draining the registry between the first note and the
            // injection would otherwise leave the restored key
            // physically down and untracked.
            self.playback
                .note_injected_key(vk, KeyboardEventType::KeyDown);
            self.suspended.remove(0);
        }
    }
    /// Playback stopped mid-chord: the suspended keys stay
    /// released (re-pressing them after the stop would hold them
    /// until the finish cleanup) and the registry already noted
    /// their KeyUps.
    fn abandon_suspended(&mut self) {
        self.suspended.clear();
    }
}

impl Drop for PasteChordGuard<'_> {
    fn drop(&mut self) {
        // Unwind path only — the normal sequence releases both keys
        // itself. Each release is contained so a second host panic
        // cannot abort the process or skip the other key.
        for (vk, down) in [(0x56, self.v_down), (self.mod_vk, self.mod_down)] {
            if down {
                let host = self.host;
                let playback = &mut *self.playback;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Checked, like `release`: a release the backend
                    // reports as not landed must keep the registry
                    // entry for the stop cleanup — noting the KeyUp
                    // anyway would forget a key that may still be
                    // physically held ('V' and the macOS Command
                    // modifier are not covered by the fixed-modifier
                    // releases). A faulting release likewise keeps
                    // the entry: the note is never reached.
                    if host.send_keybd_event_checked(vk, KeyboardEventType::KeyUp) {
                        playback.note_injected_key(vk, KeyboardEventType::KeyUp);
                    }
                }));
            }
        }
        // Suspended macro-held keys go back down on the unwind
        // path too, so playback continuing after the command
        // error keeps the macro's chord state — unless playback
        // has stopped, where they stay released like the
        // stop-in-gap path.
        if !self.playback.is_stopped() {
            for vk in std::mem::take(&mut self.suspended) {
                let host = self.host;
                let playback = &mut *self.playback;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    playback.note_injected_key(vk, KeyboardEventType::KeyDown);
                    host.send_key(vk, KeyboardEventType::KeyDown);
                    // Re-note after the injection (stop-race, as
                    // in `press`/`restore_suspended`).
                    playback.note_injected_key(vk, KeyboardEventType::KeyDown);
                }));
            }
        }
    }
}

fn send_control_v(host: &dyn PlatformHost, playback: &mut dyn PlaybackHost) {
    // An abort that already landed must not paste: this chord is the
    // one irreversible step of TYPE TEXT / PASTE, and the pauses
    // before it (300 ms snapshot wait, clipboard contention retries)
    // give the user ample time to stop playback first.
    if playback.is_stopped() {
        return;
    }
    let mod_vk = host.shortcut_modifier_vk();
    // Modifiers the macro itself holds (Keyboard KeyDown around a
    // TYPE TEXT/PASTE) change what this chord means: a held Shift
    // or Alt makes it Ctrl+Shift+V / Ctrl+Alt+V, a held 'V' is
    // released by the chord's KeyUp, and a held paste modifier
    // (exact or generic spelling) was released by the chord,
    // silently breaking the rest of the macro's chord. Suspend
    // the interfering keys for the chord and restore them after;
    // a paste modifier already held is left entirely alone.
    let held = playback.held_injected_keys();
    let mod_family = modifier_family(mod_vk);
    let mod_held = held
        .iter()
        .any(|&vk| vk == mod_vk || (mod_family.is_some() && modifier_family(vk) == mod_family));
    let mut suspended_keys: Vec<i32> = Vec::new();
    for &vk in &held {
        let interferes =
            vk == 0x56 || (modifier_family(vk).is_some() && modifier_family(vk) != mod_family);
        if interferes && !suspended_keys.contains(&vk) {
            suspended_keys.push(vk);
        }
    }
    let mut chord = PasteChordGuard {
        host,
        playback,
        mod_vk,
        mod_down: false,
        v_down: false,
        suspended: Vec::new(),
    };
    chord.suspend(&suspended_keys);
    // Track both keys in the held-input registry like the KEYBOARD
    // command does: an abort/interrupt landing in the 100ms gaps
    // below runs the stop cleanup concurrently (or exits the
    // process outright on a signal), and its fixed modifier
    // releases cover LCONTROL/RSHIFT/LMENU only — the macOS
    // Command modifier (VK_LWIN) and the 'V' itself would stay
    // physically stuck system-wide.
    if !mod_held {
        chord.press(mod_vk);
    }
    // The 100 ms gaps keep their full length while playback runs,
    // but observe the stop flag: an abort in the first gap releases
    // the modifier WITHOUT pressing 'V' (no paste after stop), and
    // an abort after 'V' went down only shortens the wait before
    // the releases, which always run.
    pause_execution(100, 0, Some(&*chord.playback));
    if chord.playback.is_stopped() {
        if !mod_held {
            chord.release(mod_vk);
        }
        chord.abandon_suspended();
        return;
    }
    chord.press(0x56); // 'V'
    pause_execution(100, 0, Some(&*chord.playback));
    chord.release(0x56);
    pause_execution(100, 0, Some(&*chord.playback));
    if !mod_held {
        chord.release(mod_vk);
    }
    if chord.playback.is_stopped() {
        chord.abandon_suspended();
    } else {
        chord.restore_suspended();
    }
}

/// The exact clipboard dance shared by TYPE TEXT / TYPE DATE / TYPE
/// ENVIRONMENT:
/// snapshot -> pause 300ms -> clear -> set text (with poll) -> pause 100ms ->
/// Ctrl+V -> pause 1000ms -> restore snapshot.
///
/// `text` is a `FnOnce` evaluated INSIDE the dance — after the clear,
/// exactly where the specified evaluates its `SetClipboardValue` argument
/// (`DateTime.Now.ToString(FormatString)` for TYPE DATE and compiled
/// TYPE ENVIRONMENT must read the clock ~400ms later than the command
/// entry, not at snapshot time). A panic inside `text()` propagates like
/// the specified `FormatException`: the clipboard is left CLEARED and the
/// snapshot is NOT restored (the specified has no `finally` around the dance).
///
/// Callers keep their own guards: TYPE TEXT returns early on empty text
/// while TYPE ENVIRONMENT pastes even an empty value (raw env value in
/// app mode, `ToString("")` -> "G" date in compiled-runner mode) — the
/// helper performs the full sequence unconditionally.
pub fn type_text_via_clipboard(
    text: impl FnOnce() -> String,
    host: &dyn PlatformHost,
    playback: &mut dyn PlaybackHost,
) {
    // The dance takes ~1.7 s before the paste chord (longer under
    // clipboard contention), all of it before anything irreversible
    // happens — so an abort landing in that window must stop the
    // command, not merely take effect at the next command boundary
    // after the text was already pasted into whatever window the
    // user has since focused. The pauses below therefore observe
    // the stop flag, and each stage re-checks it before touching
    // the clipboard further. Aborting before the clear leaves the
    // user's clipboard untouched; aborting after it restores the
    // snapshot, exactly like the normal tail. Only the post-paste
    // 1000 ms wait stays unconditional: the chord already fired,
    // and restoring early could make a slow target paste the
    // restored snapshot instead of the typed text.
    if playback.is_stopped() {
        return;
    }
    let snapshot = snapshot_all(host);
    pause_execution(300, 0, Some(&*playback));
    if playback.is_stopped() {
        return;
    }
    // Fallible clear, result deliberately ignored: a failed clear
    // is moot when the set below lands (the write replaces the
    // clipboard contents either way, so the paste still gets the
    // typed text), and when the set also fails that failure warns
    // once and the snapshot restore runs. The plain clear would
    // additionally self-report on some backends — a spurious
    // warning when the set then succeeds, a duplicate when it
    // fails — the same split CLEAR CLIPBOARD uses.
    let _ = host.clipboard_try_clear();
    let text = text();
    if playback.is_stopped() {
        restore_or_warn(snapshot, host);
        return;
    }
    let written = set_clipboard_value_stoppable(&text, host, Some(&*playback));
    if playback.is_stopped() {
        restore_or_warn(snapshot, host);
        return;
    }
    if !written {
        // The write never landed (contention gate gave up, or
        // every retry failed), so the clipboard holds the cleared
        // state — or, when the clear itself failed on the backend,
        // whatever was there before. Firing the paste chord now
        // would paste nothing or the wrong text, silently. Skip
        // the chord, restore the snapshot, and surface it once
        // (without the text), like INCREMENT CLIPBOARD does.
        host.queue_backend_warning(
            "type-text-clipboard-write-failed",
            "TYPE TEXT could not put the text on the clipboard, so \
             nothing was pasted"
                .to_string(),
        );
        restore_or_warn(snapshot, host);
        return;
    }
    pause_execution(100, 0, Some(&*playback));
    if playback.is_stopped() {
        restore_or_warn(snapshot, host);
        return;
    }
    send_control_v(host, playback);
    pause_execution(1000, 0, None);
    restore_or_warn(snapshot, host);
}

/// Port of `PasteCommand.ProcessCommand` — just the Ctrl+V sequence.
pub fn paste(host: &dyn PlatformHost, playback: &mut dyn PlaybackHost) {
    send_control_v(host, playback);
}

/// Clear the clipboard through the fallible host path. Returns
/// whether the clear was issued; `false` means the backend could not
/// clear it and the previous contents are still in place, so the
/// CLEAR CLIPBOARD command caller surfaces a one-time warning.
pub fn empty_clipboard(host: &dyn PlatformHost) -> bool {
    host.clipboard_try_clear()
}

/// Port of `IncrementClpbrdCommand.ProcessCommand`: parse the clipboard text
/// as an integer; on success write back `text + value` through
/// `set_clipboard_value` (with the same write-retry), on failure write
/// nothing and queue a one-time warning so the skip is not silent.
/// Returns whether the clipboard was updated.
///
/// The C# uses `int.TryParse` + unchecked `int` addition, so the parse is
/// i32-scoped and the sum wraps.
pub fn increment_clipboard(value: i32, host: &dyn PlatformHost) -> bool {
    increment_clipboard_stoppable(value, host, None)
}

/// [`increment_clipboard`] with a playback stop flag, for the
/// INCREMENT CLIPBOARD command: an abort during the write retries
/// must not still overwrite the clipboard.
pub(crate) fn increment_clipboard_stoppable(
    value: i32,
    host: &dyn PlatformHost,
    playback: Option<&dyn PlaybackHost>,
) -> bool {
    if playback.is_some_and(|p| p.is_stopped()) {
        return false;
    }
    let parsed = host
        .clipboard_get_text()
        .and_then(|text| parse_integer(&text));
    let Some(result) = parsed else {
        // The no-op itself is the specified behaviour (nothing is
        // written), but silent it reads as a hang in a counter
        // loop: surface it once, without the clipboard contents.
        host.queue_backend_warning(
            "increment-clipboard-not-integer",
            "INCREMENT CLIPBOARD skipped: the clipboard does not contain \
             an integer, so the counter was left unchanged"
                .to_string(),
        );
        return false;
    };
    let result = (result as i32).wrapping_add(value);
    // A contended clipboard (gate give-up) or a write that never
    // lands leaves the old text in place — report that instead of
    // claiming an update that did not happen, and surface it the
    // same way (unless the user stopped playback mid-write).
    let written = set_clipboard_value_stoppable(&result.to_string(), host, playback);
    if !written && !playback.is_some_and(|p| p.is_stopped()) {
        host.queue_backend_warning(
            "increment-clipboard-write-failed",
            "INCREMENT CLIPBOARD could not update the clipboard, so the \
             counter was left unchanged"
                .to_string(),
        );
    }
    written
}

/// Port of `ClipboardHelper.GetText` for the IF/INCREMENT commands.
pub fn clipboard_text(host: &dyn PlatformHost) -> Option<String> {
    host.clipboard_get_text()
}

/// Evaluate the `IfClipboardCommand.CompareType` flag (the part before the
/// `NOTEquals` inversion in `EvaluateCondition`, the specification).
/// `text` is the raw clipboard text (`None` = C# null).
pub fn clipboard_value_matches(
    text: Option<&str>,
    compared_text: &str,
    compare_type: ClipboardCompareType,
) -> bool {
    // `string.IsNullOrEmpty(text)` — null or "".
    if compare_type == ClipboardCompareType::Empty {
        return text.is_none_or(str::is_empty);
    }
    // All other compare types require a non-empty clipboard text.
    let Some(t) = text.filter(|s| !s.is_empty()) else {
        return false;
    };
    // Line endings are normalized on both sides before Equals/Contains:
    // stored compared text always carries CRLF (the `.mcr` `{#crlf#}`
    // unescape, and the multiline editor), while a Linux/macOS
    // clipboard holds LF text — without this a multiline Equals could
    // never match off Windows, and matched only until the macro was
    // saved and reloaded. On Windows both sides are CRLF already, so
    // the specified ordinal compare is unchanged there.
    fn normalize_line_endings(s: &str) -> std::borrow::Cow<'_, str> {
        if s.contains('\r') {
            std::borrow::Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            std::borrow::Cow::Borrowed(s)
        }
    }
    match compare_type {
        ClipboardCompareType::Equals => {
            normalize_line_endings(t) == normalize_line_endings(compared_text)
        }
        // `text.IndexOf(ComparedText) > -1` — culture-sensitive
        // (CurrentCulture): collation-ignorable chars are skipped on both
        // sides, so `"a\u{AD}b"` contains `"ab"` and vice versa.
        ClipboardCompareType::Contains => culture_contains(
            &normalize_line_endings(t),
            &normalize_line_endings(compared_text),
        ),
        ClipboardCompareType::GreaterThan => {
            // `text.IsNumeric() && ComparedText.IsNumeric()` then `double.Parse` compare.
            match (parse_numeric(t), parse_numeric(compared_text)) {
                (Some(a), Some(b)) => a > b,
                _ => false,
            }
        }
        ClipboardCompareType::Empty => unreachable!(),
    }
}

/// Same as `clipboard_value_matches` but reads the text from the host —
/// drop-in for `IfClipboardCommand.EvaluateCondition`'s flag computation.
pub fn clipboard_matches(
    host: &dyn PlatformHost,
    compared_text: &str,
    compare_type: ClipboardCompareType,
) -> bool {
    clipboard_value_matches(
        host.clipboard_get_text().as_deref(),
        compared_text,
        compare_type,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::is_numeric;
    use crate::primitives::KeyboardEventType;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// Records every clipboard/keyboard call in order.
    struct MockHost {
        log: Mutex<Vec<String>>,
        text: Mutex<String>,
        formats_supported: bool,
        /// Number of upcoming `clipboard_try_set_text` calls that report
        /// `false` (the write could not be issued — OleSetClipboard
        /// analogue) without touching `text`.
        try_fails: AtomicUsize,
        /// `clipboard_wait_for_free` result — `false` models a clipboard
        /// that stays contended past the ~1 s `GetOpenClipboardWindow`
        /// gate (terminal give-up, no write).
        gate_free: AtomicBool,
        /// When set, a successful `clipboard_try_set_text` flips `text`
        /// to this value AFTER storing the write — models another app
        /// overwriting the clipboard between our write and any
        /// (nonexistent) read-back.
        concurrent_overwrite: Mutex<Option<String>>,
        reads: AtomicU64,
        /// When set, injecting the paste modifier's KeyDown flips
        /// this stop flag — an abort landing in the first 100 ms
        /// gap of the chord.
        stop_on_modifier_down: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, injecting 'V' KeyDown panics — a backend fault
        /// mid-chord.
        panic_on_v_down: AtomicBool,
        /// VKs whose upcoming checked keybd KeyUps report failure
        /// without landing, one failure per queued entry.
        fail_keybd_up_checked: Mutex<Vec<i32>>,
        /// When set, `clipboard_try_clear` fails and leaves the
        /// contents in place (the clipboard would not open).
        clear_fails: AtomicBool,
        /// When set, the fallible snapshot restore (text or
        /// formats) fails and leaves the current contents in
        /// place.
        restore_fails: AtomicBool,
        /// `(key, message)` pairs queued via `queue_backend_warning`
        /// (recorded verbatim; dedup is the real hosts' job).
        warnings: Mutex<Vec<(String, String)>>,
    }

    impl MockHost {
        fn new(formats_supported: bool) -> Self {
            Self {
                log: Mutex::new(Vec::new()),
                text: Mutex::new(String::new()),
                formats_supported,
                try_fails: AtomicUsize::new(0),
                gate_free: AtomicBool::new(true),
                concurrent_overwrite: Mutex::new(None),
                reads: AtomicU64::new(0),
                stop_on_modifier_down: Mutex::new(None),
                panic_on_v_down: AtomicBool::new(false),
            fail_keybd_up_checked: Mutex::new(Vec::new()),
                clear_fails: AtomicBool::new(false),
                restore_fails: AtomicBool::new(false),
                warnings: Mutex::new(Vec::new()),
            }
        }
        fn with_text(self, text: &str) -> Self {
            *self.text.lock().unwrap() = text.to_string();
            self
        }
        fn failing_try_sets(self, n: usize) -> Self {
            self.try_fails.store(n, Ordering::Relaxed);
            self
        }
        fn contended(self) -> Self {
            self.gate_free.store(false, Ordering::Relaxed);
            self
        }
        fn stop_on_modifier_down(self, flag: Arc<AtomicBool>) -> Self {
            *self.stop_on_modifier_down.lock().unwrap() = Some(flag);
            self
        }
        fn clear_fails(self) -> Self {
            self.clear_fails.store(true, Ordering::Relaxed);
            self
        }
        fn restore_fails(self) -> Self {
            self.restore_fails.store(true, Ordering::Relaxed);
            self
        }
        fn fail_keybd_up_checked(self, vk: i32) -> Self {
            self.fail_keybd_up_checked.lock().unwrap().push(vk);
            self
        }
        fn panic_on_v_down(self) -> Self {
            self.panic_on_v_down.store(true, Ordering::Relaxed);
            self
        }
        fn overwrite_after_write(self, text: &str) -> Self {
            *self.concurrent_overwrite.lock().unwrap() = Some(text.to_string());
            self
        }
        fn entries(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        fn set_count(&self) -> usize {
            self.entries()
                .iter()
                .filter(|e| e.starts_with("set_text("))
                .count()
        }
        fn warnings(&self) -> Vec<(String, String)> {
            self.warnings.lock().unwrap().clone()
        }
    }

    impl PlatformHost for MockHost {
        fn clipboard_get_text(&self) -> Option<String> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Some(self.text.lock().unwrap().clone())
        }
        fn clipboard_set_text(&self, text: &str) {
            self.log.lock().unwrap().push(format!("set_text({text})"));
            *self.text.lock().unwrap() = text.to_string();
        }
        /// `SetDataObject` attempt: logs like `clipboard_set_text` (the
        /// dance tests pin that tag), returns `false` for the next
        /// `try_fails` calls, and applies `concurrent_overwrite` after a
        /// successful write.
        fn clipboard_try_set_text(&self, text: &str) -> bool {
            self.log.lock().unwrap().push(format!("set_text({text})"));
            if self.try_fails.load(Ordering::Relaxed) > 0 {
                self.try_fails.fetch_sub(1, Ordering::Relaxed);
                return false;
            }
            *self.text.lock().unwrap() = text.to_string();
            if let Some(other) = self.concurrent_overwrite.lock().unwrap().clone() {
                *self.text.lock().unwrap() = other;
            }
            true
        }
        fn clipboard_wait_for_free(&self) -> bool {
            self.gate_free.load(Ordering::Relaxed)
        }
        fn queue_backend_warning(&self, key: &str, msg: String) {
            self.warnings.lock().unwrap().push((key.to_string(), msg));
        }
        fn clipboard_clear(&self) {
            self.log.lock().unwrap().push("clear".to_string());
            self.text.lock().unwrap().clear();
        }
        fn clipboard_try_clear(&self) -> bool {
            self.log.lock().unwrap().push("clear".to_string());
            if self.clear_fails.load(Ordering::Relaxed) {
                return false;
            }
            self.text.lock().unwrap().clear();
            true
        }
        fn clipboard_try_restore_text(&self, text: &str) -> bool {
            self.log.lock().unwrap().push(format!("set_text({text})"));
            if self.restore_fails.load(Ordering::Relaxed) {
                return false;
            }
            *self.text.lock().unwrap() = text.to_string();
            true
        }
        fn clipboard_try_restore_formats(&self, snapshot: Box<dyn Any + Send>) -> bool {
            self.log.lock().unwrap().push("restore_formats".to_string());
            if self.restore_fails.load(Ordering::Relaxed) {
                return false;
            }
            if let Ok(saved) = snapshot.downcast::<String>() {
                *self.text.lock().unwrap() = *saved;
            }
            true
        }
        fn clipboard_snapshot_formats(&self) -> Option<Box<dyn Any + Send>> {
            if !self.formats_supported {
                return None;
            }
            self.log
                .lock()
                .unwrap()
                .push("snapshot_formats".to_string());
            Some(Box::new("snap".to_string()) as Box<dyn Any + Send>)
        }
        fn clipboard_restore_formats(&self, snapshot: Box<dyn Any + Send>) {
            self.log.lock().unwrap().push("restore_formats".to_string());
            if let Ok(saved) = snapshot.downcast::<String>() {
                *self.text.lock().unwrap() = *saved;
            }
        }
        fn send_key(&self, vk: i32, event: KeyboardEventType) {
            self.log
                .lock()
                .unwrap()
                .push(format!("key({vk},{event:?})"));
        }
        fn send_keybd_event(&self, vk: i32, event: KeyboardEventType) {
            self.log
                .lock()
                .unwrap()
                .push(format!("keybd_event({vk},{event:?})"));
            if event == KeyboardEventType::KeyDown && vk != 0x56 {
                if let Some(flag) = self.stop_on_modifier_down.lock().unwrap().as_ref() {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            if vk == 0x56
                && event == KeyboardEventType::KeyDown
                && self.panic_on_v_down.load(Ordering::Relaxed)
            {
                panic!("backend fault on V down");
            }
        }
        fn send_keybd_event_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
            if event == KeyboardEventType::KeyUp {
                let mut slot = self.fail_keybd_up_checked.lock().unwrap();
                if let Some(pos) = slot.iter().position(|&v| v == vk) {
                    slot.remove(pos);
                    return false;
                }
            }
            self.send_keybd_event(vk, event);
            true
        }
    }

    struct MockPlayback {
        stopped: Arc<AtomicBool>,
        noted_keys: Vec<(i32, KeyboardEventType)>,
    }

    impl MockPlayback {
        fn running() -> Self {
            Self {
                stopped: Arc::new(AtomicBool::new(false)),
                noted_keys: Vec::new(),
            }
        }
        fn stopped() -> Self {
            Self {
                stopped: Arc::new(AtomicBool::new(true)),
                noted_keys: Vec::new(),
            }
        }
        fn stop_flag(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.stopped)
        }
    }

    impl PlaybackHost for MockPlayback {
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::Relaxed)
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {}
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
        fn note_injected_key(&mut self, vk: i32, event: KeyboardEventType) {
            self.noted_keys.push((vk, event));
        }
        fn held_injected_keys(&self) -> Vec<i32> {
            let mut held: Vec<i32> = Vec::new();
            for &(vk, event) in &self.noted_keys {
                match event {
                    KeyboardEventType::KeyDown => {
                        if !held.contains(&vk) {
                            held.push(vk);
                        }
                    }
                    KeyboardEventType::KeyUp => held.retain(|&h| h != vk),
                    KeyboardEventType::KeyPress => {}
                }
            }
            held
        }
    }

    fn ctrl_v_keys() -> Vec<String> {
        // SendControlV must route through `send_keybd_event` (the
        // keybd_event port), NOT the generic `send_key` path.
        vec![
            "keybd_event(162,KeyDown)".to_string(),
            "keybd_event(86,KeyDown)".to_string(),
            "keybd_event(86,KeyUp)".to_string(),
            "keybd_event(162,KeyUp)".to_string(),
        ]
    }

    #[test]
    fn paste_notes_held_keys_for_stop_cleanup() {
        // Regression: SendControlV injected modifier+'V' without
        // noting them in the held-input registry, so an
        // abort/interrupt in the 100ms gaps left them stuck (the
        // stop cleanup's fixed releases do not cover the macOS
        // Command modifier or 'V'). Every down/up must be noted,
        // in injection order, balanced at the end. Downs are noted
        // twice — before AND after injection — so a stop draining
        // the registry between the first note and the injection
        // cannot leave the landed down untracked.
        let host = MockHost::new(true);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert_eq!(
            playback.noted_keys,
            vec![
                (162, KeyboardEventType::KeyDown),
                (162, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyUp),
                (162, KeyboardEventType::KeyUp),
            ]
        );
        assert_eq!(host.entries(), ctrl_v_keys());
    }

    #[test]
    fn paste_and_type_text_do_nothing_when_already_stopped() {
        // Regression: the dance's pauses ignored the stop flag, so
        // aborting during TYPE TEXT still cleared the clipboard and
        // pasted the text ~1.7 s later. Already-stopped entry must
        // touch neither clipboard nor keys, and must not even
        // evaluate the text producer.
        let host = MockHost::new(false).with_text("keep");
        let mut playback = MockPlayback::stopped();
        paste(&host, &mut playback);
        type_text_via_clipboard(
            || panic!("text producer must not run when stopped"),
            &host,
            &mut playback,
        );
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
    }

    #[test]
    fn type_text_stop_during_snapshot_pause_leaves_clipboard_untouched() {
        // Abort landing in the 300 ms snapshot pause: return
        // promptly, no clear/set/paste, clipboard as it was.
        let host = MockHost::new(false).with_text("keep");
        let mut playback = MockPlayback::running();
        let flag = playback.stop_flag();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert!(
            start.elapsed() < Duration::from_millis(1000),
            "elapsed {:?}",
            start.elapsed()
        );
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
    }

    #[test]
    fn type_text_stop_after_clear_restores_snapshot_without_pasting() {
        // Abort observed after the clear (here flipped by the text
        // producer itself): the snapshot goes back, the typed text
        // is never written and no chord fires.
        let host = MockHost::new(false).with_text("keep");
        let mut playback = MockPlayback::running();
        let flag = playback.stop_flag();
        type_text_via_clipboard(
            move || {
                flag.store(true, Ordering::Relaxed);
                "typed".to_string()
            },
            &host,
            &mut playback,
        );
        assert_eq!(
            host.entries(),
            vec!["clear".to_string(), "set_text(keep)".to_string()]
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
    }

    #[test]
    fn type_text_write_never_lands_skips_paste_restores_and_warns() {
        // Contention gate gives up: the typed text never reaches
        // the clipboard, so firing Ctrl+V would paste the cleared
        // state (or stale content when the clear also failed).
        // The chord must not fire, the snapshot goes back, and the
        // skip is surfaced once instead of reading as typed text
        // that silently never appeared.
        let host = MockHost::new(false).with_text("keep").contended();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(
            host.entries(),
            vec!["clear".to_string(), "set_text(keep)".to_string()]
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-write-failed");
        assert!(!warnings[0].1.contains("typed"));
    }

    #[test]
    fn type_text_clear_fails_but_set_lands_pastes_without_warning() {
        // The dance's internal clear is best-effort: when it fails
        // but the set lands, the write has replaced the contents
        // either way, so the paste gets the typed text and no
        // warning is due (the plain clear used to self-report on
        // some backends — spurious here, duplicate when the set
        // also failed).
        let host = MockHost::new(false).with_text("keep").clear_fails();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        let entries = host.entries();
        assert!(
            entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
            "paste chord must fire: {entries:?}"
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_clear_and_set_fail_warns_once_and_restores() {
        // Clear fails AND the write never lands (contention gate):
        // no paste of the stale contents, exactly one warning
        // (the write failure — the clear must not add its own),
        // and the snapshot restore still runs.
        let host = MockHost::new(false)
            .with_text("keep")
            .clear_fails()
            .contended();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(
            host.entries(),
            vec!["clear".to_string(), "set_text(keep)".to_string()]
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-write-failed");
    }

    #[test]
    fn type_text_restore_fails_after_paste_warns_once() {
        // Set + paste succeed but the snapshot restore does not
        // land: the user's previous contents are lost and the
        // typed text stays on the clipboard. That must surface
        // once instead of happening silently (the plain restore
        // write reported nothing on most backends).
        for formats in [false, true] {
            let host = MockHost::new(formats).with_text("keep").restore_fails();
            let mut playback = MockPlayback::running();
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
            let entries = host.entries();
            assert!(
                entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
                "paste chord must fire (formats={formats}): {entries:?}"
            );
            assert_eq!(host.text.lock().unwrap().clone(), "typed");
            let warnings = host.warnings();
            assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
            assert_eq!(warnings[0].0, "type-text-clipboard-restore-failed");
            assert!(!warnings[0].1.contains("typed"));
            assert!(!warnings[0].1.contains("keep"));
        }
    }

    #[test]
    fn type_text_write_and_restore_fail_warn_both_losses() {
        // Write never lands AND the restore does not either: the
        // two warnings report different losses (nothing pasted;
        // previous contents gone), so both queue, in that order.
        let host = MockHost::new(false)
            .with_text("keep")
            .contended()
            .restore_fails();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert!(playback.noted_keys.is_empty());
        assert_eq!(host.text.lock().unwrap().clone(), "");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-write-failed".to_string(),
                "type-text-clipboard-restore-failed".to_string(),
            ]
        );
    }

    #[test]
    fn type_text_stop_after_clear_restore_fails_still_warns() {
        // Abort observed after the clear: no write, no paste, and
        // the restore attempt still runs — its failure loses the
        // previous contents just the same, so it warns even
        // though playback stopped (unlike the write warning,
        // which a stop suppresses because the write may have
        // been abandoned on purpose).
        let host = MockHost::new(false).with_text("keep").restore_fails();
        let mut playback = MockPlayback::running();
        let flag = playback.stop_flag();
        type_text_via_clipboard(
            move || {
                flag.store(true, Ordering::Relaxed);
                "typed".to_string()
            },
            &host,
            &mut playback,
        );
        assert!(playback.noted_keys.is_empty());
        assert_eq!(host.text.lock().unwrap().clone(), "");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-restore-failed");
    }

    #[test]
    fn type_text_stop_during_write_retries_abandons_write_and_paste() {
        // Every write attempt fails (contention): the retry loop
        // alone would burn ~3 s and then still fire Ctrl+V. An
        // abort mid-retries ends the loop, restores the snapshot
        // and never pastes.
        let host = MockHost::new(false)
            .with_text("keep")
            .failing_try_sets(usize::MAX);
        let mut playback = MockPlayback::running();
        let flag = playback.stop_flag();
        std::thread::spawn(move || {
            // Past the 300 ms snapshot pause, inside the retries.
            std::thread::sleep(Duration::from_millis(600));
            flag.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert!(
            start.elapsed() < Duration::from_millis(2000),
            "elapsed {:?}",
            start.elapsed()
        );
        assert!(
            !host.entries().iter().any(|e| e.starts_with("keybd_event")),
            "no paste chord after stop: {:?}",
            host.entries()
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
    }

    #[test]
    fn paste_stop_in_first_gap_releases_modifier_without_pressing_v() {
        // Abort lands after the modifier went down: release it and
        // never press 'V' — the paste must not happen, and the
        // registry notes stay balanced.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false).stop_on_modifier_down(playback.stop_flag());
        paste(&host, &mut playback);
        assert_eq!(
            host.entries(),
            vec![
                "keybd_event(162,KeyDown)".to_string(),
                "keybd_event(162,KeyUp)".to_string(),
            ]
        );
        assert_eq!(
            playback.noted_keys,
            vec![
                (162, KeyboardEventType::KeyDown),
                (162, KeyboardEventType::KeyDown),
                (162, KeyboardEventType::KeyUp),
            ]
        );
    }

    #[test]
    fn paste_panic_mid_chord_releases_both_keys() {
        // Backend fault on the 'V' KeyDown: the panic propagates,
        // but both keys get their KeyUp (and registry note) instead
        // of staying held while playback continues.
        let host = MockHost::new(false).panic_on_v_down();
        let mut playback = MockPlayback::running();
        let r =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| paste(&host, &mut playback)));
        assert!(r.is_err());
        assert_eq!(
            host.entries(),
            vec![
                "keybd_event(162,KeyDown)".to_string(),
                "keybd_event(86,KeyDown)".to_string(),
                "keybd_event(86,KeyUp)".to_string(),
                "keybd_event(162,KeyUp)".to_string(),
            ]
        );
        assert_eq!(
            playback.noted_keys,
            vec![
                (162, KeyboardEventType::KeyDown),
                (162, KeyboardEventType::KeyDown),
                // 'V' down panicked, so no post-injection re-note.
                (86, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyUp),
                (162, KeyboardEventType::KeyUp),
            ]
        );
    }

    #[test]
    fn paste_drop_checked_release_failure_keeps_registry_entry() {
        // The drop path is the last release attempt for a chord
        // interrupted by a backend fault: if that release reports
        // failure (checked, no panic), the registry entry must
        // survive for the stop cleanup instead of being noted up
        // and forgotten while the modifier may still be held.
        let host = MockHost::new(false)
            .panic_on_v_down()
            .fail_keybd_up_checked(162);
        let mut playback = MockPlayback::running();
        let r =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| paste(&host, &mut playback)));
        assert!(r.is_err());
        assert_eq!(
            host.entries(),
            vec![
                "keybd_event(162,KeyDown)".to_string(),
                "keybd_event(86,KeyDown)".to_string(),
                // 'V' released on drop; the modifier release
                // reported failure and landed nothing.
                "keybd_event(86,KeyUp)".to_string(),
            ]
        );
        assert_eq!(playback.held_injected_keys(), vec![162]);
    }

    #[test]
    fn paste_suspends_and_restores_macro_held_shift() {
        // A macro holding Shift (Keyboard ShiftRight KeyDown) around
        // TYPE TEXT/PASTE used to fire Ctrl+Shift+V — paste-special
        // or nothing in many apps — instead of Ctrl+V. The held
        // Shift must be released for the chord and re-pressed after
        // it, so the macro's chord state survives the paste.
        let host = MockHost::new(false);
        let mut playback = MockPlayback::running();
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let mut expected = vec!["key(161,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        expected.push("key(161,KeyDown)".to_string());
        assert_eq!(host.entries(), expected);
        assert_eq!(
            playback.noted_keys,
            vec![
                (161, KeyboardEventType::KeyDown),
                (161, KeyboardEventType::KeyUp),
                // Chord downs and the restored Shift are noted
                // before AND after injection (stop-race re-note).
                (162, KeyboardEventType::KeyDown),
                (162, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyDown),
                (86, KeyboardEventType::KeyUp),
                (162, KeyboardEventType::KeyUp),
                (161, KeyboardEventType::KeyDown),
                (161, KeyboardEventType::KeyDown),
            ]
        );
    }

    #[test]
    fn paste_does_not_release_macro_held_paste_modifier() {
        // Ctrl already held by the macro (exact LControl, or the
        // generic Control VK): the chord must not press/release it
        // — releasing it silently broke every following command in
        // the macro's Ctrl chord (the next KeyPress fired bare).
        for held_vk in [162, 17] {
            let host = MockHost::new(false);
            let mut playback = MockPlayback::running();
            playback.note_injected_key(held_vk, KeyboardEventType::KeyDown);
            paste(&host, &mut playback);
            assert_eq!(
                host.entries(),
                vec![
                    "keybd_event(86,KeyDown)".to_string(),
                    "keybd_event(86,KeyUp)".to_string(),
                ],
                "held vk {held_vk}"
            );
            assert_eq!(
                playback.noted_keys,
                vec![
                    (held_vk, KeyboardEventType::KeyDown),
                    // 'V' down noted before AND after injection.
                    (86, KeyboardEventType::KeyDown),
                    (86, KeyboardEventType::KeyDown),
                    (86, KeyboardEventType::KeyUp),
                ],
                "held vk {held_vk}"
            );
        }
    }

    #[test]
    fn paste_suspends_held_alt_and_v_in_reverse_and_restores_in_order() {
        // Alt held turns the chord into Ctrl+Alt+V; 'V' itself held
        // would be released by the chord's KeyUp. Both are
        // suspended (reverse press order) and restored (press
        // order) around a plain Ctrl+V.
        let host = MockHost::new(false);
        let mut playback = MockPlayback::running();
        playback.note_injected_key(164, KeyboardEventType::KeyDown);
        playback.note_injected_key(86, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let mut expected = vec!["key(86,KeyUp)".to_string(), "key(164,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        expected.push("key(164,KeyDown)".to_string());
        expected.push("key(86,KeyDown)".to_string());
        assert_eq!(host.entries(), expected);
    }

    #[test]
    fn paste_stop_in_first_gap_does_not_restore_suspended_shift() {
        // Abort after the paste modifier went down: no 'V', and the
        // suspended Shift stays released — re-pressing it after the
        // user stopped would hold it until the finish cleanup.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false).stop_on_modifier_down(playback.stop_flag());
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        assert_eq!(
            host.entries(),
            vec![
                "key(161,KeyUp)".to_string(),
                "keybd_event(162,KeyDown)".to_string(),
                "keybd_event(162,KeyUp)".to_string(),
            ]
        );
    }

    #[test]
    fn paste_panic_mid_chord_restores_suspended_shift() {
        // Backend fault on the 'V' KeyDown with Shift suspended:
        // the unwind path restores Shift like the normal path, so
        // playback continuing after the command error keeps the
        // macro's chord state.
        let host = MockHost::new(false).panic_on_v_down();
        let mut playback = MockPlayback::running();
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        let r =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| paste(&host, &mut playback)));
        assert!(r.is_err());
        let mut expected = vec!["key(161,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        expected.push("key(161,KeyDown)".to_string());
        assert_eq!(host.entries(), expected);
    }

    #[test]
    fn type_text_huge_and_special_text_round_trips_through_dance() {
        // 150k+ chars with emoji (surrogate pairs in UTF-16),
        // combining marks, tabs, CRLF/LF and an embedded NUL: the
        // clipboard payload must be byte-identical to the command
        // text (no truncation, no per-char path), and the prior
        // clipboard content is restored afterwards.
        let unit = "dòng \u{1F600} e\u{301}\t\r\n\0end\n";
        let big = unit.repeat(8_000);
        assert!(big.chars().count() > 100_000);
        let host = MockHost::new(false).with_text("keep");
        let mut playback = MockPlayback::running();
        let expected = big.clone();
        type_text_via_clipboard(move || big, &host, &mut playback);
        let entries = host.entries();
        assert!(
            entries.contains(&format!("set_text({expected})")),
            "typed payload must reach the clipboard verbatim"
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.starts_with("keybd_event"))
                .cloned()
                .collect::<Vec<_>>(),
            ctrl_v_keys()
        );
    }

    #[test]
    fn type_text_dance_exact_sequence_and_timings() {
        let host = MockHost::new(true).with_text("old");
        // Pretend the snapshot captured "old" for restore purposes.
        // (snapshot_formats is opaque; restore just logs.)
        let mut playback = MockPlayback::running();

        let start = Instant::now();
        type_text_via_clipboard(|| "hi".to_string(), &host, &mut playback);
        let elapsed = start.elapsed();

        // 300 + 100 + (3x100 ctrl-v) + 1000 = ~1700ms of pauses.
        assert!(
            elapsed >= Duration::from_millis(1600),
            "elapsed {elapsed:?}"
        );

        let expected = [
            "snapshot_formats".to_string(),
            "clear".to_string(),
            "set_text(hi)".to_string(),
            "restore_formats".to_string(),
        ];
        // Filter out the interleaved Ctrl+V key events and compare the
        // clipboard-side skeleton.
        let entries = host.entries();
        let clipboard_calls: Vec<&String> =
            entries.iter().filter(|e| !e.starts_with("key")).collect();
        assert_eq!(clipboard_calls, expected.iter().collect::<Vec<_>>());

        // Ctrl+V sits between set_text and restore_formats.
        let keys = &entries;
        let set_pos = keys.iter().position(|e| e == "set_text(hi)").unwrap();
        let restore_pos = keys.iter().position(|e| e == "restore_formats").unwrap();
        assert_eq!(&keys[set_pos + 1..restore_pos], &ctrl_v_keys()[..]);
    }

    #[test]
    fn type_text_dance_text_only_fallback_restores_text() {
        let host = MockHost::new(false).with_text("keep me");
        let mut playback = MockPlayback::running();

        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);

        let entries = host.entries();
        // No all-formats calls at all.
        assert!(!entries.iter().any(|e| e.contains("formats")));
        // The typed text was set mid-dance, then the snapshot text restored.
        assert!(entries.contains(&"set_text(typed)".to_string()));
        let last_set = entries
            .iter()
            .rposition(|e| e.starts_with("set_text("))
            .unwrap();
        assert_eq!(entries[last_set], "set_text(keep me)");
        assert_eq!(host.text.lock().unwrap().clone(), "keep me");
    }

    #[test]
    fn type_text_dance_evaluates_text_after_clear_before_set() {
        // The `FnOnce` runs where the specified evaluates the SetClipboardValue
        // argument: post-clear, pre-set — and a panic there leaves the
        // clipboard CLEARED with no snapshot restore (no `finally`).
        let host = MockHost::new(false).with_text("old");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(
            || {
                // The snapshot+300ms pause already ran; clipboard is cleared.
                assert_eq!(host.text.lock().unwrap().clone(), "");
                "fresh".to_string()
            },
            &host,
            &mut playback,
        );
        let entries = host.entries();
        let clear_pos = entries.iter().position(|e| e == "clear").unwrap();
        let set_pos = entries.iter().position(|e| e == "set_text(fresh)").unwrap();
        assert!(clear_pos < set_pos);

        // Panic inside the producer: propagates, clipboard stays cleared,
        // snapshot never restored (text stays "" — no trailing set_text).
        let host2 = MockHost::new(false).with_text("keep");
        let mut playback2 = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| panic!("boom"), &host2, &mut playback2)
        }));
        assert!(r.is_err());
        assert_eq!(host2.text.lock().unwrap().clone(), "");
        assert!(
            !host2.entries().iter().any(|e| e == "set_text(keep)"),
            "no restore after mid-dance panic"
        );
    }

    #[test]
    fn set_clipboard_value_single_write_no_readback() {
        // Happy path: gate passes, first `SetDataObject` attempt lands —
        // ONE write, ZERO clipboard reads (the specified behaviour has no read-back
        // anywhere in `SetClipboardValue`).
        let host = MockHost::new(false);
        let start = Instant::now();
        set_clipboard_value("abc", &host);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(host.text.lock().unwrap().clone(), "abc");
        assert_eq!(host.set_count(), 1);
        assert_eq!(host.reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn set_clipboard_value_gives_up_when_contended() {
        // the specification — a clipboard that stays open past
        // the ~1 s `GetOpenClipboardWindow` gate returns WITHOUT writing:
        // terminal, no retry, no write attempt at all.
        let host = MockHost::new(false).contended();
        let start = Instant::now();
        set_clipboard_value("abc", &host);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(host.set_count(), 0, "contended gate must not write");
        assert_eq!(host.text.lock().unwrap().clone(), "");
    }

    #[test]
    fn set_clipboard_value_retries_the_write_like_setdataobject() {
        // Reference `Clipboard.SetDataObject(value, copy, 20, 150)`
        //: when every write attempt fails the
        // WRITE is retried 20×150 ms (~3 s) — keyed on the write's own
        // failure, never on a read-back.
        let host = MockHost::new(false).failing_try_sets(usize::MAX);
        let start = Instant::now();
        set_clipboard_value("never lands", &host);
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(2900),
            "elapsed {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(4500), "elapsed {elapsed:?}");
        // 1 initial attempt + 20 retries = 21 write attempts.
        assert_eq!(host.set_count(), 21, "write attempts");
        // No read-back anywhere — the specified behaviour never reads the clipboard
        // back in `SetClipboardValue`.
        assert_eq!(host.reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn set_clipboard_value_stops_retrying_once_write_lands() {
        // `SetDataObject` returns as soon as a set succeeds — a write
        // that lands on the 3rd attempt ends the loop (~2×150 ms of
        // retries), it does not burn the whole budget.
        let host = MockHost::new(false).failing_try_sets(2);
        let start = Instant::now();
        set_clipboard_value("late", &host);
        let elapsed = start.elapsed();
        assert_eq!(host.set_count(), 3, "write attempts");
        assert!(elapsed >= Duration::from_millis(250), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_millis(1500), "elapsed {elapsed:?}");
        assert_eq!(host.text.lock().unwrap().clone(), "late");
    }

    #[test]
    fn set_clipboard_value_never_overwrites_concurrent_change() {
        // w8-clipboard-cmds F1: the old read-back retry misread a
        // concurrent clipboard change as a failed write and overwrote
        // it. With no read-back, another app's write that lands right
        // after ours is left alone — exactly like the specified
        // fire-and-forget `SetDataObject`.
        let host = MockHost::new(false).overwrite_after_write("other app");
        set_clipboard_value("ours", &host);
        assert_eq!(host.set_count(), 1, "single write, no rewrite");
        assert_eq!(
            host.text.lock().unwrap().clone(),
            "other app",
            "concurrent clipboard change must NOT be overwritten"
        );
    }

    #[test]
    fn set_clipboard_value_fire_and_forget_when_set_cannot_fail() {
        // A host whose write cannot report failure (the trait default:
        // `clipboard_try_set_text` delegates to `clipboard_set_text` +
        // `true`) gets the specified single fire-and-forget write —
        // like `SetDataObject` with no observable `OleSetClipboard`
        // error. `clipboard_get_text` -> None (headless default) changes
        // nothing: there is no read-back to skip.
        struct WriteOnly;
        impl PlatformHost for WriteOnly {
            fn clipboard_set_text(&self, _text: &str) {}
        }
        let start = Instant::now();
        set_clipboard_value("abc", &WriteOnly);
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn paste_sends_ctrl_v_sequence() {
        let host = MockHost::new(false);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert_eq!(host.entries(), ctrl_v_keys());
    }

    #[test]
    fn increment_clipboard_adds_and_writes_back() {
        let host = MockHost::new(false).with_text("41");
        assert!(increment_clipboard(1, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "42");
        assert!(host.entries().contains(&"set_text(42)".to_string()));

        // Negative values work too.
        assert!(increment_clipboard(-50, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "-8");

        // A long zero-padded counter (spreadsheet/serial style) is a
        // valid .NET int — it must increment, not silently no-op.
        let host = MockHost::new(false).with_text("00000000000000000000041");
        assert!(increment_clipboard(1, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "42");
    }

    #[test]
    fn increment_clipboard_parse_failure_writes_nothing() {
        for bad in ["abc", "", "12.5", "  "] {
            let host = MockHost::new(false).with_text(bad);
            assert!(!increment_clipboard(1, &host), "input {bad:?}");
            assert!(
                !host.entries().iter().any(|e| e.starts_with("set_text(")),
                "input {bad:?} must not write"
            );
            assert_eq!(host.text.lock().unwrap().clone(), bad);
        }
        // None clipboard text also does nothing.
        struct NoClipboard;
        impl PlatformHost for NoClipboard {}
        let host = NoClipboard;
        assert!(!increment_clipboard(1, &host));
    }

    #[test]
    fn increment_clipboard_dotnet_int_edges() {
        // `int.TryParse` (NumberStyles.Integer) accepts surrounding
        // ASCII whitespace and a leading sign; the write-back is the
        // bare sum, so padding/sign/leading zeros are normalized
        // away — including for a zero step from a hand-edited .mcr
        // (the edit dialog rejects 0, the file format does not).
        for (text, step, expected) in [
            (" 41\r\n", 1, "42"),
            ("\t-41 ", 1, "-40"),
            ("+41", -41, "0"),
            ("-0", 1, "1"),
            (" 007 ", 0, "7"),
            // Unchecked i32 addition wraps at both ends, exactly
            // like the specified `result + Value`.
            ("2147483647", 1, "-2147483648"),
            ("-2147483648", -1, "2147483647"),
            ("2147483647", 2147483647, "-2"),
        ] {
            let host = MockHost::new(false).with_text(text);
            assert!(increment_clipboard(step, &host), "input {text:?}");
            assert_eq!(
                host.text.lock().unwrap().clone(),
                expected,
                "input {text:?} step {step}"
            );
        }

        // Out-of-i32-range values, thousands separators, decimals
        // and non-ASCII digits all fail `int.TryParse`: no write,
        // clipboard untouched (a huge digit run must not overflow
        // the parser into a wrong accept either).
        for bad in [
            "2147483648",
            "-2147483649",
            "99999999999999999999999999999999999999",
            "1,000",
            "41.0",
            "4 1",
            "\u{661}\u{662}", // Arabic-Indic digits
            "\u{A0}41\u{A0}", // NBSP is not .NET IsWhite
        ] {
            let host = MockHost::new(false).with_text(bad);
            assert!(!increment_clipboard(1, &host), "input {bad:?}");
            assert_eq!(host.text.lock().unwrap().clone(), bad, "input {bad:?}");
            assert_eq!(host.set_count(), 0, "input {bad:?} must not write");
        }
    }

    #[test]
    fn increment_clipboard_reports_failed_write() {
        // Regression: a parseable clipboard whose write never lands
        // (contention gate gives up, or every SetDataObject retry
        // fails) used to report `true` — "clipboard was updated" —
        // while the old text stayed in place.
        let host = MockHost::new(false).with_text("41").contended();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "41");
        assert_eq!(host.set_count(), 0, "gate give-up must not write");

        // Same honesty from the shared write helper itself.
        let host = MockHost::new(false).contended();
        assert!(!set_clipboard_value("42", &host));
        let host = MockHost::new(false);
        assert!(set_clipboard_value("42", &host));
        assert_eq!(host.text.lock().unwrap().clone(), "42");
    }

    #[test]
    fn increment_clipboard_surfaces_silent_no_op() {
        // A non-integer (or empty) clipboard makes INCREMENT
        // CLIPBOARD a no-op; in a counter loop that reads as a hang
        // with no clue why. The branch semantics stay (nothing is
        // written), but the skip must surface once via the warning
        // queue — without leaking the clipboard contents into it.
        for bad in ["abc", "", "12.5"] {
            let host = MockHost::new(false).with_text(bad);
            assert!(!increment_clipboard(1, &host), "input {bad:?}");
            let warnings = host.warnings();
            assert_eq!(warnings.len(), 1, "input {bad:?}: {warnings:?}");
            assert_eq!(warnings[0].0, "increment-clipboard-not-integer");
            assert!(
                warnings[0].1.contains("INCREMENT CLIPBOARD"),
                "input {bad:?}: {warnings:?}"
            );
            if !bad.is_empty() {
                assert!(
                    !warnings[0].1.contains(bad),
                    "warning must not carry clipboard contents: {warnings:?}"
                );
            }
        }

        // A parseable clipboard whose write never lands is the same
        // silent stall from the user's seat — surface it too.
        let host = MockHost::new(false).with_text("41").contended();
        assert!(!increment_clipboard(1, &host));
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].0, "increment-clipboard-write-failed");

        // Success stays quiet, and so does an already-stopped
        // playback (the user aborted; a warning would be noise).
        let host = MockHost::new(false).with_text("41");
        assert!(increment_clipboard(1, &host));
        assert!(host.warnings().is_empty(), "{:?}", host.warnings());

        let host = MockHost::new(false).with_text("abc");
        let playback = MockPlayback::stopped();
        assert!(!increment_clipboard_stoppable(1, &host, Some(&playback)));
        assert!(host.warnings().is_empty(), "{:?}", host.warnings());
    }

    #[test]
    fn clear_then_if_clipboard_empty_and_paste_still_sends_chord() {
        // CLEAR CLIPBOARD leaves empty-but-readable text on the real
        // backends: IF CLIPBOARD Empty matches, Equals against ""
        // does not (non-Empty compares require non-empty text), and
        // a following PASTE still emits Ctrl+V — the target app
        // decides what an empty paste does, like the specified
        // behaviour. Newline/unicode contents are equally opaque to
        // PASTE: it never reads the clipboard at all.
        let host = MockHost::new(false).with_text("line1\n\u{1F600}");
        empty_clipboard(&host);
        assert_eq!(host.text.lock().unwrap().clone(), "");
        assert!(clipboard_matches(
            &host,
            "anything",
            ClipboardCompareType::Empty
        ));
        assert!(!clipboard_matches(&host, "", ClipboardCompareType::Equals));
        assert!(!increment_clipboard(1, &host), "cleared clipboard");

        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert_eq!(
            host.entries()
                .iter()
                .filter(|e| e.starts_with("keybd_event"))
                .cloned()
                .collect::<Vec<_>>(),
            ctrl_v_keys()
        );
    }

    #[test]
    fn snapshot_restore_roundtrip_text_fallback() {
        let host = MockHost::new(false).with_text("original");
        let snap = snapshot_all(&host);
        host.clipboard_clear();
        *host.text.lock().unwrap() = "changed".to_string();
        restore(snap, &host);
        assert_eq!(host.text.lock().unwrap().clone(), "original");
    }

    #[test]
    fn clipboard_value_matches_all_compare_types() {
        use ClipboardCompareType::*;
        // Empty: null or "" only.
        assert!(clipboard_value_matches(None, "x", Empty));
        assert!(clipboard_value_matches(Some(""), "x", Empty));
        assert!(!clipboard_value_matches(Some("a"), "x", Empty));
        // Non-empty text required for the rest.
        assert!(!clipboard_value_matches(None, "x", Equals));
        assert!(!clipboard_value_matches(Some(""), "x", Equals));
        // Equals / Contains are ordinal, case-sensitive.
        assert!(clipboard_value_matches(Some("abc"), "abc", Equals));
        assert!(!clipboard_value_matches(Some("Abc"), "abc", Equals));
        assert!(clipboard_value_matches(Some("xxabcxx"), "abc", Contains));
        assert!(!clipboard_value_matches(Some("ABC"), "abc", Contains));
        // GreaterThan is numeric double compare.
        assert!(clipboard_value_matches(Some("2.5"), "2", GreaterThan));
        assert!(!clipboard_value_matches(Some("2"), "2.5", GreaterThan));
        assert!(!clipboard_value_matches(Some("abc"), "1", GreaterThan));
        assert!(!clipboard_value_matches(Some("10"), "abc", GreaterThan));
        // Signed zero compares equal to zero either way round;
        // Equals stays textual, so "-0" is not "0" there.
        assert!(!clipboard_value_matches(Some("-0"), "0", GreaterThan));
        assert!(!clipboard_value_matches(Some("0"), "-0", GreaterThan));
        assert!(!clipboard_value_matches(Some("-0"), "0", Equals));
        assert!(clipboard_value_matches(Some("-0"), "-0", Equals));
    }

    #[test]
    fn clipboard_value_matches_line_endings() {
        use ClipboardCompareType::*;
        // Stored compared text always carries CRLF (the `.mcr`
        // `{#crlf#}` unescape), while a Linux/macOS clipboard holds
        // LF text — Equals/Contains must not depend on which side
        // uses which line ending.
        assert!(clipboard_value_matches(Some("a\nb"), "a\r\nb", Equals));
        assert!(clipboard_value_matches(Some("a\r\nb"), "a\nb", Equals));
        assert!(clipboard_value_matches(Some("a\rb"), "a\nb", Equals));
        assert!(clipboard_value_matches(Some("xa\nby"), "a\r\nb", Contains));
        assert!(!clipboard_value_matches(Some("a\nb"), "a\r\nc", Equals));
        assert!(!clipboard_value_matches(Some("a\n\nb"), "a\r\nb", Equals));
    }

    #[test]
    fn clipboard_matches_reads_host() {
        let host = MockHost::new(false).with_text("hello world");
        assert!(clipboard_matches(
            &host,
            "world",
            ClipboardCompareType::Contains
        ));
        assert!(!clipboard_matches(
            &host,
            "bye",
            ClipboardCompareType::Equals
        ));
    }

    #[test]
    fn is_numeric_helper_used_by_greater_than() {
        // .NET `double.TryParse` accepts group separators and whitespace.
        assert!(is_numeric("1e3"));
        assert!(is_numeric("-4.5"));
        assert!(is_numeric("1,000"));
        assert!(is_numeric(" 5 "));
        assert!(!is_numeric("abc"));
        assert!(!is_numeric(""));
    }
}
