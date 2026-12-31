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
use std::cell::Cell;
use std::time::Duration;

use crate::command::{parse_integer, parse_numeric, pause_execution};
use crate::host::{ClipboardFormatsSnapshot, ClipboardTextRead, PlatformHost, PlaybackHost};
use crate::primitives::{
    culture_contains, is_collation_ignorable, ClipboardCompareType, KeyboardEventType,
};

/// `Clipboard.SetDataObject(value, copy, 20, 150)`:
/// the desktop UI retries the WRITE up to 20 times at 150 ms intervals (~3 s)
/// when `OleSetClipboard` fails. These constants bound that write-retry
/// loop — there is NO read-back verify anywhere in the specified behaviour.
const SET_CLIPBOARD_RETRIES: u32 = 20;
const SET_CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(150);

/// Cap on the clipboard snapshot the TYPE TEXT dance takes before
/// clearing the clipboard (total format payload on the
/// all-formats path, UTF-8 bytes on the text fallback), and on
/// the whole-clipboard reads that have no tighter bound
/// (IF CLIPBOARD Contains/GreaterThan, [`clipboard_text`]).
/// Matches the Wayland portal's long-standing uncapped-read cap:
/// an ordinary copied document/image set fits comfortably, while
/// a several-hundred-MB clipboard is refused up front instead of
/// being materialized (on Windows, once per duplicated format)
/// and re-published seconds later, with the OOM/hang that risks
/// mid-playback. Past the cap the dance still types, but the
/// restore is skipped or degraded to the in-cap text and the
/// loss is warned about (once per failure stretch; a clean
/// restore re-arms it) — see [`ClipboardSnapshot::TooLarge`].
pub const MAX_CLIPBOARD_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;

/// Cap on a clipboard read that only needs an integer
/// (INCREMENT CLIPBOARD, REPEAT count from clipboard). Generous
/// next to any real counter — leading zeros and padding included
/// — so the parse result is unchanged for plausible contents,
/// while a huge clipboard is refused before allocation instead
/// of being copied just to fail `int.TryParse`.
pub(crate) const MAX_CLIPBOARD_NUMERIC_BYTES: usize = 64 * 1024;

/// Whether an advertised clipboard format name (X11 target /
/// Wayland MIME type) carries non-text content a text-only
/// snapshot cannot retain: images and other media, rich text,
/// file lists. Plain-text spellings and owner metadata beside
/// the text (source-url, editor-data, …) are not content the
/// restore would visibly lose, so they do not count — warning
/// on every rich-editor copy's metadata would drown the real
/// image/file loss this exists to surface. MIME parameters do
/// not change what a type carries (`text/html;charset=utf-8`
/// is still the rich text, `text/uri-list;charset=utf-8` still
/// the file list — the same parameterized spellings the
/// text/plain reader accepts), so classification is on the
/// essence before any `;`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn clipboard_format_is_non_text_content(format: &str) -> bool {
    let format = format
        .split(';')
        .next()
        .unwrap_or(format)
        .trim()
        .to_ascii_lowercase();
    format.starts_with("image/")
        || format.starts_with("audio/")
        || format.starts_with("video/")
        || format.starts_with("x-special/")
        || matches!(
            format.as_str(),
            "pixmap"
                | "bitmap"
                | "text/html"
                | "text/rtf"
                | "application/rtf"
                | "application/pdf"
                | "text/uri-list"
        )
}

/// Warning keys for the clipboard failures outside the
/// snapshot/restore dance (whose loss warnings re-arm in
/// [`restore_or_warn`]). Each warns once per failure stretch:
/// repeats with no intervening success stay silent so a loop
/// cannot stack dialogs, but the corresponding operation
/// succeeding re-arms its key
/// ([`PlatformHost::forget_backend_warning_key`]), so a later
/// failure — of whatever the user copied since — warns again
/// instead of staying silent for the host's whole lifetime.
/// Dialog caps are not refunded by a re-arm.
pub(crate) const WARN_TYPE_TEXT_WRITE_FAILED: &str = "type-text-clipboard-write-failed";
pub(crate) const WARN_TYPE_TEXT_SUPERSEDED: &str = "type-text-clipboard-superseded";
pub(crate) const WARN_INCREMENT_WRITE_FAILED: &str = "increment-clipboard-write-failed";
pub(crate) const WARN_SET_WRITE_FAILED: &str = "set-clipboard-write-failed";
pub(crate) const WARN_CLEAR_FAILED: &str = "clear-clipboard-write-failed";
pub(crate) const WARN_INCREMENT_NOT_INTEGER: &str = "increment-clipboard-not-integer";
pub(crate) const WARN_REPEAT_NOT_INTEGER: &str = "repeat-clipboard-count-not-integer";
pub(crate) const WARN_INCREMENT_READ_FAILED: &str = "increment-clipboard-read-failed";
pub(crate) const WARN_REPEAT_READ_FAILED: &str = "repeat-clipboard-count-read-failed";
pub(crate) const WARN_IF_TOO_LARGE: &str = "if-clipboard-text-too-large";
pub(crate) const WARN_IF_READ_FAILED: &str = "if-clipboard-read-failed";
pub(crate) const WARN_TYPE_ENV_UNDEFINED: &str = "type-environment-variable-undefined";
pub(crate) const WARN_PASTE_CHORD_FAILED: &str = "paste-chord-failed";
pub(crate) const WARN_PASTE_HELD_KEY_RESTORE_FAILED: &str = "paste-chord-held-key-restore-failed";
pub(crate) const WARN_PASTE_RELEASE_FAILED: &str = "paste-chord-release-failed";

/// A clipboard write or clear landed: re-arm every
/// write-failed warning (TYPE TEXT / INCREMENT / SET share
/// the one write path, and CLEAR opens the clipboard the
/// same way, so one success proves the clipboard writable
/// again for all four — a landed SET re-arms the clear
/// warning and a landed clear re-arms the write warnings,
/// or a second failure after the intervening success stays
/// latched silent).
fn rearm_clipboard_write_warnings(host: &dyn PlatformHost) {
    for key in [
        WARN_TYPE_TEXT_WRITE_FAILED,
        WARN_INCREMENT_WRITE_FAILED,
        WARN_SET_WRITE_FAILED,
        WARN_CLEAR_FAILED,
    ] {
        host.forget_backend_warning_key(key);
    }
}

/// The clipboard proved readable again: re-arm every
/// read-failed warning (IF CLIPBOARD, INCREMENT CLIPBOARD
/// and the REPEAT count share the one text-read path, so one
/// reader's landed read proves readability for all three —
/// or a second failure after the intervening success stays
/// latched silent). An oversize read counts here: its size
/// was determined, so the clipboard was readable even though
/// the text was not returned.
fn rearm_clipboard_read_failed_warnings(host: &dyn PlatformHost) {
    for key in [
        WARN_INCREMENT_READ_FAILED,
        WARN_REPEAT_READ_FAILED,
        WARN_IF_READ_FAILED,
    ] {
        host.forget_backend_warning_key(key);
    }
}

/// A clipboard text read landed within its cap: re-arm the
/// read-failed warnings and the IF CLIPBOARD too-large
/// warning (a landed integer read fits its 64 KiB cap, far
/// under the IF cap, and a landed IF read is the too-large
/// warning's own recovery, so either proves the clipboard
/// fits again).
fn rearm_clipboard_read_warnings(host: &dyn PlatformHost) {
    rearm_clipboard_read_failed_warnings(host);
    host.forget_backend_warning_key(WARN_IF_TOO_LARGE);
}

/// A landed clipboard read whose text is an integer: re-arm
/// the INCREMENT / REPEAT not-integer warnings. Those used
/// to re-arm only on their own integer read parsing a value,
/// so an IF CLIPBOARD read (or TYPE TEXT snapshot baseline)
/// that provably saw a counter in between left a later
/// non-integer skip latched silent. A landed non-integer
/// read re-arms nothing, so a loop over non-integer contents
/// still warns once per stretch.
fn rearm_clipboard_not_integer_warnings(host: &dyn PlatformHost, text: &str) {
    if parse_integer(text).is_some() {
        host.forget_backend_warning_key(WARN_INCREMENT_NOT_INTEGER);
        host.forget_backend_warning_key(WARN_REPEAT_NOT_INTEGER);
    }
}

/// A clipboard text read's outcome, for the readers that are
/// not themselves warning sources (`clipboard_text`, the TYPE
/// TEXT snapshot baseline and dance-internal re-checks): a
/// landed read re-arms the read-failed warnings, and the IF
/// too-large warning when the text seen fits the IF cap; an
/// oversize read re-arms read-failed only (its size was
/// determined, so the clipboard was readable, but it does
/// not prove the contents fit again); a failed read
/// (`Text(None)`) re-arms nothing. Not-integer re-arming
/// stays with the caller, which knows whether the text seen
/// is the user's contents or the dance's own typed text.
fn rearm_on_clipboard_read(host: &dyn PlatformHost, read: &ClipboardTextRead) {
    match read {
        ClipboardTextRead::Text(Some(text)) => {
            rearm_clipboard_read_failed_warnings(host);
            if text.len() <= MAX_CLIPBOARD_SNAPSHOT_BYTES {
                host.forget_backend_warning_key(WARN_IF_TOO_LARGE);
            }
        }
        ClipboardTextRead::Text(None) => {}
        ClipboardTextRead::TooLarge => rearm_clipboard_read_failed_warnings(host),
    }
}

/// Re-arm the playback clipboard-read warnings after a read
/// made outside the engine's own readers — the editor's paste
/// and copy read-back (`crates/ui/src/edit_flow.rs`), which
/// read the same OS clipboard through the same host and so
/// prove the same recovery, but used to leave every warning
/// latched. Semantics mirror the internal readers exactly
/// ([`rearm_on_clipboard_read`] plus the not-integer rule): a
/// landed read re-arms the read-failed warnings and, when the
/// text seen fits the IF cap, the too-large warning; an
/// oversize read re-arms read-failed only; a failed read
/// (`Text(None)`) re-arms nothing. A landed integer re-arms
/// the not-integer warnings only when it is the user's
/// contents: `own_contents` marks text the caller itself just
/// put there (the copy read-back seeing its own copy land),
/// which — like the TYPE TEXT dance's own typed integer —
/// must not re-arm, or a copy/INCREMENT loop would warn on
/// every iteration. A landed non-integer re-arms no
/// not-integer warning either way, so a loop over non-integer
/// contents still warns once per stretch.
pub fn rearm_clipboard_warnings_after_read(
    host: &dyn PlatformHost,
    read: &ClipboardTextRead,
    own_contents: bool,
) {
    rearm_on_clipboard_read(host, read);
    if !own_contents {
        if let ClipboardTextRead::Text(Some(text)) = read {
            rearm_clipboard_not_integer_warnings(host, text);
        }
    }
}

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
    /// `None` = the snapshot read produced no text at all: no
    /// clipboard backend, or the read failed. That is NOT an
    /// empty clipboard — the shipped backends read an empty (or
    /// non-text) clipboard as `Some("")`, which restores the
    /// empty state — so nothing was retained to put back:
    /// `restore` is a no-op and reports `false`, and the dance
    /// warns that the previous contents may be lost instead
    /// of overwriting them silently.
    Text(Option<String>),
    /// The clipboard passed [`MAX_CLIPBOARD_SNAPSHOT_BYTES`], so
    /// no faithful snapshot was retained: `restore` puts back
    /// only `fallback_text` (the in-cap text channel, when the
    /// all-formats payload alone was oversize — duplicated text
    /// formats, a large image beside a caption) and reports
    /// `false`, so the dance warns that the previous contents
    /// could not be fully restored instead of losing them
    /// silently. `None` fallback = nothing is restored (the
    /// typed text stays on the clipboard).
    TooLarge {
        fallback_text: Option<String>,
    },
    /// The all-formats snapshot could not be taken faithfully
    /// (clipboard would not open, enumeration failed part-way,
    /// or a format could not be copied —
    /// [`ClipboardFormatsSnapshot::Partial`] — or this backend
    /// snapshots text only while the clipboard provably holds
    /// non-text content), so no partial
    /// format list was retained: `restore` puts back only
    /// `fallback_text` (the text channel, when it could be read)
    /// and reports `false`, so the dance warns that non-text
    /// formats may be lost instead of silently restoring a
    /// subset. `None` fallback = nothing is restored.
    Incomplete {
        fallback_text: Option<String>,
    },
}

/// Port of `ClipboardHelper.Snapshot()`: prefer the all-formats snapshot,
/// fall back to the current clipboard text. Both reads are
/// bounded by [`MAX_CLIPBOARD_SNAPSHOT_BYTES`]; past it the
/// snapshot is [`ClipboardSnapshot::TooLarge`] rather than an
/// unbounded copy of the user's clipboard.
pub fn snapshot_all(host: &dyn PlatformHost) -> ClipboardSnapshot {
    snapshot_all_capped(host, MAX_CLIPBOARD_SNAPSHOT_BYTES)
}

fn snapshot_all_capped(host: &dyn PlatformHost, max_bytes: usize) -> ClipboardSnapshot {
    snapshot_all_capped_with_baseline(host, max_bytes, None)
}

/// [`snapshot_all_capped`] with the text channel already read
/// (`baseline`, capped at `max_bytes`): the read doubles as the
/// degraded snapshots' fallback and as the text-only snapshot,
/// so the TYPE TEXT dance can fingerprint the clipboard before
/// snapshotting without reading the text twice. Reading the
/// baseline BEFORE the formats snapshot is load-bearing: a copy
/// landing between the two then differs from the baseline at
/// the pre-clear re-check and is re-snapshotted, instead of the
/// baseline matching the newer copy while the snapshot still
/// holds the older contents.
fn snapshot_all_capped_with_baseline(
    host: &dyn PlatformHost,
    max_bytes: usize,
    baseline: Option<ClipboardTextRead>,
) -> ClipboardSnapshot {
    // The baseline read landed before the snapshot: if it
    // provably saw an integer clipboard, a later non-integer
    // INCREMENT/REPEAT skip is a new stretch and warns again.
    if let Some(baseline) = &baseline {
        rearm_on_clipboard_read(host, baseline);
        if let ClipboardTextRead::Text(Some(text)) = baseline {
            rearm_clipboard_not_integer_warnings(host, text);
        }
    }
    // Text-channel fallback shared by the degraded snapshots:
    // the text alone may fit/read even when the formats together
    // do not (the same text duplicated across formats, a large
    // or uncopyable non-text payload beside a caption).
    let fallback_text = |host: &dyn PlatformHost| match &baseline {
        Some(ClipboardTextRead::Text(text)) => text.clone(),
        Some(ClipboardTextRead::TooLarge) => None,
        None => match host.clipboard_get_text_capped(max_bytes) {
            read @ ClipboardTextRead::Text(_) => {
                rearm_on_clipboard_read(host, &read);
                let ClipboardTextRead::Text(text) = read else {
                    unreachable!()
                };
                if let Some(text) = &text {
                    rearm_clipboard_not_integer_warnings(host, text);
                }
                text
            }
            ClipboardTextRead::TooLarge => {
                rearm_on_clipboard_read(host, &ClipboardTextRead::TooLarge);
                None
            }
        },
    };
    match host.clipboard_snapshot_formats_capped(max_bytes) {
        ClipboardFormatsSnapshot::Snapshot(snap) => ClipboardSnapshot::Formats(snap),
        ClipboardFormatsSnapshot::TooLarge => ClipboardSnapshot::TooLarge {
            fallback_text: fallback_text(host),
        },
        ClipboardFormatsSnapshot::Partial => ClipboardSnapshot::Incomplete {
            fallback_text: fallback_text(host),
        },
        ClipboardFormatsSnapshot::Unsupported => {
            let read = baseline.unwrap_or_else(|| host.clipboard_get_text_capped(max_bytes));
            rearm_on_clipboard_read(host, &read);
            if let ClipboardTextRead::Text(Some(text)) = &read {
                rearm_clipboard_not_integer_warnings(host, text);
            }
            match read {
                // Text-only backend, but the clipboard provably
                // holds non-text content (an image beside or
                // instead of the text — image-only reads as
                // empty text): retaining only the text channel
                // and restoring it cleanly would silently
                // replace that content, so degrade like a
                // partial all-formats snapshot. Unknown
                // (`None`) keeps the quiet text snapshot.
                ClipboardTextRead::Text(text)
                    if host.clipboard_has_non_text_content() == Some(true) =>
                {
                    ClipboardSnapshot::Incomplete {
                        fallback_text: text,
                    }
                }
                ClipboardTextRead::Text(text) => ClipboardSnapshot::Text(text),
                ClipboardTextRead::TooLarge => ClipboardSnapshot::TooLarge {
                    fallback_text: None,
                },
            }
        }
    }
}

/// Snapshot for the TYPE TEXT dance plus the fingerprints
/// read just before it — the change counter first, then the
/// text-channel baseline — so a copy made during the 300 ms
/// snapshot pause can be told from the snapshotted contents
/// at the pre-clear re-check
/// ([`clipboard_changed_since_snapshot`],
/// [`clipboard_counter_changed`]). The counter is sampled
/// BEFORE the baseline and the snapshot: a copy landing
/// while either is being taken then differs from it at the
/// re-check and is re-snapshotted, instead of the counter
/// already including a same-text copy the snapshot missed.
fn snapshot_with_baseline(
    host: &dyn PlatformHost,
) -> (ClipboardSnapshot, ClipboardTextRead, Option<u64>) {
    let counter = host.clipboard_change_counter();
    let baseline = host.clipboard_get_text_capped(MAX_CLIPBOARD_SNAPSHOT_BYTES);
    let snapshot = snapshot_all_capped_with_baseline(
        host,
        MAX_CLIPBOARD_SNAPSHOT_BYTES,
        Some(baseline.clone()),
    );
    (snapshot, baseline, counter)
}

/// Whether the clipboard change counter positively moved
/// from `baseline` to `current` — the clipboard was replaced
/// in between, in any format, even one leaving the plain
/// text identical (rich text re-copied over the same text,
/// one image over another), which the text-channel checks
/// cannot see. Only positive evidence counts, mirroring
/// them: `None` on either side (no counter on this backend,
/// or a failed read) cannot tell a newer copy from an
/// unreadable moment, so it is never a change. Callers
/// baseline the counter after the dance's own clear/write,
/// whose replacements move it too, so a difference here is
/// never the dance itself.
fn clipboard_counter_changed(baseline: Option<u64>, current: Option<u64>) -> bool {
    matches!((baseline, current), (Some(old), Some(new)) if old != new)
}

/// Whether the text channel positively differs from the
/// snapshot-time `baseline` — a copy made after the snapshot
/// (during the snapshot pause, or while the snapshot itself
/// was being taken) that the dance's clear would otherwise
/// destroy and its restore would then overwrite with the
/// older snapshot. Only positive evidence counts, mirroring
/// [`clipboard_changed_since`]: a failed read on either side
/// (`Text(None)`) cannot tell a newer copy from a transient
/// failure, and two oversize reads cannot tell one huge copy
/// from another, so both keep the original snapshot. A
/// current text past the baseline's length (`TooLarge` at
/// that cap) or one that now fits under the snapshot cap
/// where the baseline did not is provably different.
///
/// The text channel alone cannot see a change that leaves
/// the text identical (one image copied over another, rich
/// text re-copied with the same plain text) — the all-formats
/// snapshot is opaque — so the pre-clear re-check pairs this
/// with the change counter ([`clipboard_counter_changed`])
/// where the backend has one; without a counter such a copy
/// is still undetectable and the snapshot restores over it.
fn clipboard_changed_since_snapshot(
    baseline: &ClipboardTextRead,
    current: &ClipboardTextRead,
) -> bool {
    match (baseline, current) {
        (ClipboardTextRead::Text(Some(old)), ClipboardTextRead::Text(Some(new))) => old != new,
        (ClipboardTextRead::Text(Some(_)), ClipboardTextRead::TooLarge)
        | (ClipboardTextRead::TooLarge, ClipboardTextRead::Text(Some(_))) => true,
        _ => false,
    }
}

/// Whether the dance should re-snapshot before clearing: the
/// clipboard positively changed since the snapshot — on the
/// text channel, or on the change counter, which also sees
/// a same-text/rich-format re-copy — or the snapshot
/// retained nothing faithful (degraded/unreadable)
/// while the text channel has become readable since — the
/// re-snapshot then captures the current contents instead of
/// warning over a loss that has not happened yet. A clean
/// all-formats snapshot with an unreadable baseline is kept:
/// there is no positive evidence of a change, and a transient
/// re-snapshot failure must not downgrade it.
fn should_resnapshot_before_clear(
    snapshot: &ClipboardSnapshot,
    baseline: &ClipboardTextRead,
    current: &ClipboardTextRead,
    baseline_counter: Option<u64>,
    current_counter: Option<u64>,
) -> bool {
    if clipboard_changed_since_snapshot(baseline, current)
        || clipboard_counter_changed(baseline_counter, current_counter)
    {
        return true;
    }
    matches!(baseline, ClipboardTextRead::Text(None))
        && !matches!(current, ClipboardTextRead::Text(None))
        && !matches!(
            snapshot,
            ClipboardSnapshot::Formats(_) | ClipboardSnapshot::Text(Some(_))
        )
}

/// Port of `ClipboardHelper.Restore()`: string snapshots go back through
/// the fallible restore write; format snapshots through the fallible
/// format restore. Returns whether the restore was issued — `false`
/// means the backend knows it did not land and the clipboard no
/// longer holds the snapshot contents, so the TYPE TEXT dance
/// surfaces a warning. A text snapshot that retained
/// nothing (`Text(None)` — the snapshot read produced no text)
/// restores nothing and likewise reports `false`: whatever was
/// on the clipboard before the dance is not coming back. A
/// [`ClipboardSnapshot::TooLarge`] or
/// [`ClipboardSnapshot::Incomplete`] restores only its fallback
/// text (if any) and reports `false`: the previous contents are
/// not fully back either way.
pub fn restore(snapshot: ClipboardSnapshot, host: &dyn PlatformHost) -> bool {
    match snapshot {
        ClipboardSnapshot::Formats(snap) => host.clipboard_try_restore_formats(snap),
        ClipboardSnapshot::Text(Some(text)) => host.clipboard_try_restore_text(&text),
        ClipboardSnapshot::Text(None) => false,
        ClipboardSnapshot::TooLarge { fallback_text }
        | ClipboardSnapshot::Incomplete { fallback_text } => {
            if let Some(text) = fallback_text {
                let _ = host.clipboard_try_restore_text(&text);
            }
            false
        }
    }
}

/// The five lost-clipboard warnings, one per cause: an
/// unreadable snapshot, an incomplete all-formats snapshot, an
/// oversize snapshot, a restore write that did not land, and
/// a clipboard that changed under the dance so the restore
/// was skipped to keep the newer contents. Distinct keys (and
/// messages), so one cause never latches another's first
/// warning; the shared list is also what a successful restore
/// re-arms (see [`restore_or_warn`]).
fn clipboard_loss_warnings() -> [(&'static str, String); 5] {
    [
        (
            "type-text-clipboard-snapshot-unreadable",
            "TYPE TEXT could not read the previous clipboard \
             contents to snapshot them, so they could not be \
             restored and the clipboard may no longer hold them"
                .to_string(),
        ),
        (
            "type-text-clipboard-snapshot-incomplete",
            "TYPE TEXT could not snapshot every clipboard format, \
             so the previous clipboard contents may not have been \
             restored in full"
                .to_string(),
        ),
        (
            "type-text-clipboard-snapshot-too-large",
            format!(
                "TYPE TEXT could not restore the previous clipboard \
                 contents in full: they were too large to snapshot \
                 (limit {} bytes)",
                MAX_CLIPBOARD_SNAPSHOT_BYTES
            ),
        ),
        (
            "type-text-clipboard-restore-failed",
            "TYPE TEXT could not restore the previous clipboard \
             contents, so the clipboard may no longer hold them"
                .to_string(),
        ),
        (
            "type-text-clipboard-changed-during-type",
            "TYPE TEXT did not restore the previous clipboard \
             contents because the clipboard changed while it \
             was typing, so the newer contents were kept"
                .to_string(),
        ),
    ]
}

/// Whether the clipboard's text channel positively differs
/// from `expected` — what the dance itself last left there
/// (the cleared state, or the typed text). The dance holds
/// the clipboard for over a second after its write, longer
/// while the write retries, and a copy made in that window
/// is newer than the snapshot: restoring over it would
/// silently destroy a deliberate copy to put back older
/// contents. Only positive evidence counts: a read that
/// produces no text (`Text(None)` — no backend, or the read
/// failed) cannot tell a newer copy from a transient
/// failure, so the restore proceeds as before rather than
/// sacrificing the snapshot to every unreadable moment; a
/// current text longer than `expected` (`TooLarge` at that
/// cap) is provably not what the dance left. The read is
/// capped at `expected`'s length, so checking never
/// materializes a newer copy larger than the typed text.
/// A NUL in `expected` truncates the text channel on some
/// backends, so its pre-NUL prefix also counts as unchanged.
fn clipboard_changed_since(host: &dyn PlatformHost, expected: &str) -> bool {
    let read = host.clipboard_get_text_capped(expected.len());
    rearm_on_clipboard_read(host, &read);
    match read {
        ClipboardTextRead::TooLarge => true,
        ClipboardTextRead::Text(Some(current)) => {
            let changed = current != expected
                && expected
                    .split_once('\0')
                    .is_none_or(|(prefix, _)| current != prefix);
            if changed {
                // A newer copy the user made during the dance:
                // if it is an integer, a later non-integer
                // skip is a new stretch. The unchanged case is
                // the dance's own cleared/typed contents, which
                // must not re-arm — typing an integer in a loop
                // would then warn on every INCREMENT iteration,
                // the asymmetry a landed SET already has.
                rearm_clipboard_not_integer_warnings(host, &current);
            }
            changed
        }
        ClipboardTextRead::Text(None) => false,
    }
}

/// Whether the clipboard positively changed under the dance
/// since the state it last accounted for: `expected` is the
/// text it itself left there (the cleared state, or the
/// typed text), or `None` when it left nothing of its own
/// (its clear never landed, or it just adopted the current
/// contents as its snapshot), in which case the snapshot-time
/// `baseline` is the accounted state. `counter` is the change
/// counter baselined at that same moment. Only positive
/// evidence counts, as in the checks this combines
/// ([`clipboard_changed_since`],
/// [`clipboard_changed_since_snapshot`],
/// [`clipboard_counter_changed`]): a same-text/rich-format
/// re-copy is visible only through the counter, so without
/// one it is still undetectable. The text is read before the
/// counter, closest to whatever the caller does next, so a
/// copy landing between the two still moves the counter.
fn clipboard_changed_under_dance(
    host: &dyn PlatformHost,
    expected: Option<&str>,
    baseline: &ClipboardTextRead,
    counter: Option<u64>,
) -> bool {
    let text_changed = match expected {
        Some(expected) => clipboard_changed_since(host, expected),
        None => {
            let cap = match baseline {
                ClipboardTextRead::Text(Some(text)) => text.len(),
                _ => MAX_CLIPBOARD_SNAPSHOT_BYTES,
            };
            let current = host.clipboard_get_text_capped(cap);
            rearm_on_clipboard_read(host, &current);
            if let ClipboardTextRead::Text(Some(text)) = &current {
                // Nothing of the dance's own is on the
                // clipboard in this branch, so an integer seen
                // here is the user's contents.
                rearm_clipboard_not_integer_warnings(host, text);
            }
            clipboard_changed_since_snapshot(baseline, &current)
        }
    };
    text_changed || clipboard_counter_changed(counter, host.clipboard_change_counter())
}

/// Restore the dance's snapshot, warning when the restore
/// write did not land: the user's previous clipboard contents
/// are then gone (the clipboard holds the typed text or the
/// cleared state), which must not happen silently. Distinct
/// from the write-failed warning — a failed write AND a
/// failed restore queue both, since they report different
/// losses. An oversize snapshot gets its own warning naming
/// the size limit, an incomplete all-formats snapshot its own
/// naming the partial copy, and a snapshot whose read
/// produced no text (`Text(None)`) its own naming the failed
/// read, since those losses were decided at snapshot time,
/// not by a failed write; they are only queued here, once
/// the clipboard has actually been disturbed (an abort during
/// the snapshot pause leaves the contents untouched and stays
/// quiet).
///
/// Each cause warns once per failure stretch: repeats with no
/// intervening success stay silent (a TYPE TEXT loop losing
/// the clipboard every iteration must not stack dialogs), but
/// a restore that lands cleanly re-arms every loss warning —
/// the clipboard demonstrably works again, so a later loss,
/// of whatever the user copied since, is new information and
/// warns again (as a distinct occurrence line, within the
/// warning gate's dialog caps) instead of staying silent for
/// the host's whole lifetime.
///
/// `expected` is what the dance itself last left on the
/// clipboard's text channel, when it knows (`None` when its
/// clear never landed, so the pre-dance contents may still
/// be in place and putting the snapshot back over them is
/// the intended restore). `expected_counter` is the change
/// counter baselined at that same moment — after the dance's
/// own clear/write, or, when neither landed, at snapshot
/// time, so any move since is someone else's replacement.
/// When the text channel positively differs from `expected`
/// or the counter positively moved, something newer was
/// copied while the dance ran (the counter also sees a
/// same-text or rich-format re-copy): the restore — fallback
/// text included — is skipped so the newer copy survives,
/// and the un-restored snapshot warns under its own key, in
/// addition to any snapshot-time loss, since they report
/// different losses.
fn restore_or_warn(
    snapshot: ClipboardSnapshot,
    host: &dyn PlatformHost,
    expected: Option<&str>,
    expected_counter: Option<u64>,
) {
    let loss = match &snapshot {
        ClipboardSnapshot::Text(None) => Some(0),
        ClipboardSnapshot::Incomplete { .. } => Some(1),
        ClipboardSnapshot::TooLarge { .. } => Some(2),
        _ => None,
    };
    // Each half of the changed check is contained on its own:
    // a faulting read (backend panic) is no positive evidence
    // of a newer copy — like an unreadable read, it must not
    // sacrifice the snapshot, and on the unwind paths the
    // guard's containment would otherwise swallow the check
    // fault with the restore write never issued, leaving the
    // cleared state or the typed text in place. Containing
    // the halves separately keeps a fault in one from masking
    // positive evidence from the other.
    let text_changed = expected.is_some_and(|expected| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            clipboard_changed_since(host, expected)
        }))
        .unwrap_or(false)
    });
    let counter_changed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        clipboard_counter_changed(expected_counter, host.clipboard_change_counter())
    }))
    .unwrap_or(false);
    if text_changed || counter_changed {
        let warnings = clipboard_loss_warnings();
        if let Some(loss) = loss {
            let (key, msg) = warnings[loss].clone();
            host.queue_backend_warning(key, msg);
        }
        let (key, msg) = warnings[4].clone();
        host.queue_backend_warning(key, msg);
        return;
    }
    // The restore write itself is contained the same way: a
    // fault inside it (backend panic mid-write, after the
    // snapshot was consumed) is a failed restore, not a new
    // command error. Uncontained it unwound out of the dance
    // on the normal path — turning a landed paste into a
    // command error with the typed text left in place and no
    // restore-failed warning — and on the unwind paths the
    // guard's containment swallowed it silently, masking the
    // loss behind the original fault. Whether the fault
    // landed before or after the write took effect is
    // unknowable here, so it warns like a `false` return
    // (whose message already says the clipboard *may* no
    // longer hold the previous contents) and never re-arms.
    let restored =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| restore(snapshot, host)))
            .unwrap_or(false);
    if restored {
        for (key, msg) in clipboard_loss_warnings() {
            host.forget_backend_warning(key, &msg);
        }
        // The restore write landing also proves the clipboard
        // writable again, like a landed SET/CLEAR, so it
        // re-arms the write/clear failure warnings too. The
        // converse deliberately does not hold: a landed
        // SET/CLEAR/write does not re-arm the loss warnings,
        // because the dance's own clear/write land before
        // every restore and would then warn on every
        // iteration of a loop whose restore persistently
        // fails — only a clean restore re-arms those.
        rearm_clipboard_write_warnings(host);
    } else {
        let (key, msg) = clipboard_loss_warnings()[loss.unwrap_or(3)].clone();
        host.queue_backend_warning(key, msg);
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
    matches!(
        set_clipboard_value_guarded(text, host, playback, None, None),
        ClipboardWrite::Written
    )
}

/// Outcome of a guarded clipboard write: the write landed,
/// it never landed (gate/retry give-up or a stop), or the
/// guard found the clipboard superseded before an attempt
/// and no write was issued over the newer contents.
enum ClipboardWrite {
    Written,
    Failed,
    Superseded,
}

/// [`set_clipboard_value_stoppable`] with a pre-write guard
/// for the TYPE TEXT dance: `guard` reports whether the
/// clipboard still holds what the dance last accounted for,
/// and is consulted after the contention gate and before
/// every retry attempt — the two windows (up to ~1 s in the
/// gate, 150 ms between retries) where a copy made after
/// the dance's clear would otherwise be overwritten by the
/// write and then silently lost under the snapshot restore,
/// the counter re-baselined after the write swallowing it.
/// A superseded clipboard is left untouched for the caller
/// to adopt as its new snapshot; the residual race is only
/// a copy landing between the guard's last read and the
/// write attempt itself, which no check-then-write sequence
/// without an atomic compare-and-swap can close.
///
/// `overwrite_in_flight`, when given, is set for exactly the
/// span of each write attempt (and the warning re-arm after
/// one lands): a fault inside that span may leave the write
/// landed but unaccounted for, which the caller's restore
/// guard must not mistake for a newer copy. It stays set on
/// `Written` until the caller has re-baselined what it left
/// on the clipboard; every other outcome clears it.
fn set_clipboard_value_guarded(
    text: &str,
    host: &dyn PlatformHost,
    playback: Option<&dyn PlaybackHost>,
    guard: Option<&dyn Fn() -> bool>,
    overwrite_in_flight: Option<&Cell<bool>>,
) -> ClipboardWrite {
    let stopped = || playback.is_some_and(|p| p.is_stopped());
    let superseded = || guard.is_some_and(|guard| !guard());
    if stopped() {
        return ClipboardWrite::Failed;
    }
    // the specification — ~1 s contention gate; a clipboard
    // that stays open is left untouched and the function returns.
    if !host.clipboard_wait_for_free() {
        return ClipboardWrite::Failed;
    }
    if stopped() {
        return ClipboardWrite::Failed;
    }
    if superseded() {
        return ClipboardWrite::Superseded;
    }
    // the specification — `SetDataObject(value, copy, 20, 150)`:
    // initial attempt, then up to 20 write retries at 150 ms, stopping
    // at the first success. No read-back, no verify poll.
    if let Some(flag) = overwrite_in_flight {
        flag.set(true);
    }
    if host.clipboard_try_set_text(text) {
        rearm_clipboard_write_warnings(host);
        return ClipboardWrite::Written;
    }
    if let Some(flag) = overwrite_in_flight {
        flag.set(false);
    }
    for _ in 0..SET_CLIPBOARD_RETRIES {
        pause_execution(SET_CLIPBOARD_RETRY_DELAY.as_millis() as i32, 0, playback);
        if stopped() {
            return ClipboardWrite::Failed;
        }
        if superseded() {
            return ClipboardWrite::Superseded;
        }
        if let Some(flag) = overwrite_in_flight {
            flag.set(true);
        }
        if host.clipboard_try_set_text(text) {
            rearm_clipboard_write_warnings(host);
            return ClipboardWrite::Written;
        }
        if let Some(flag) = overwrite_in_flight {
            flag.set(false);
        }
    }
    // the desktop UI returns after the last retry regardless of outcome — the
    // port does the same (silent give-up, like the specified's empty catch).
    ClipboardWrite::Failed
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
    /// Macro-held modifiers released for the chord, in press
    /// order, still to be re-pressed once the chord is done.
    suspended: Vec<i32>,
    /// A macro-held 'V' was released for the chord. Unlike a
    /// modifier it is never re-pressed: a fresh 'V' key-down is
    /// input in the target (a literal "v", or a second paste /
    /// Alt+V / Win+V under a restored or still-held modifier),
    /// so it stays released and the lost hold warns once from
    /// `restore_suspended`.
    released_held_v: bool,
}

impl PasteChordGuard<'_> {
    /// Press one chord key through the checked path. `false` =
    /// the backend knows the KeyDown did not land (injection
    /// blocked/failed): the down flag and registry entry are
    /// cleared again, and the caller must abort the chord —
    /// pressing 'V' after a failed modifier would type a literal
    /// "v" into the target, and a failed 'V' pasted nothing while
    /// the macro carried on believing it had. A panic keeps the
    /// flag set, so the drop path still retries the release.
    fn press(&mut self, vk: i32) -> bool {
        self.playback.note_chord_key(vk, KeyboardEventType::KeyDown);
        if vk == 0x56 {
            self.v_down = true;
        } else {
            self.mod_down = true;
        }
        if !self
            .host
            .send_keybd_event_checked(vk, KeyboardEventType::KeyDown)
        {
            if vk == 0x56 {
                self.v_down = false;
            } else {
                self.mod_down = false;
            }
            self.playback.note_chord_key(vk, KeyboardEventType::KeyUp);
            return false;
        }
        // Re-note after the injection: a stop landing between the
        // first note and the injection drains the registry and
        // releases before the key physically goes down, so without
        // this the down lands past the cleanup untracked (the
        // registry dedups, so the repeat is free normally).
        self.playback.note_chord_key(vk, KeyboardEventType::KeyDown);
        true
    }
    fn release(&mut self, vk: i32) -> bool {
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
            return false;
        }
        // The chord key let go cleanly: a later stuck release
        // is a new failure, not a repeat of the latched one.
        self.host
            .forget_backend_warning_key(WARN_PASTE_RELEASE_FAILED);
        self.playback.note_chord_key(vk, KeyboardEventType::KeyUp);
        if vk == 0x56 {
            self.v_down = false;
        } else {
            self.mod_down = false;
        }
        true
    }
    /// Release macro-held keys that would change the chord's
    /// meaning (a held Shift/Alt turns Ctrl+V into Ctrl+Shift+V /
    /// Ctrl+Alt+V — paste-special or nothing in many apps — and a
    /// held 'V' would be released by the chord's own KeyUp).
    /// Released in reverse press order through `send_key`, the
    /// path that pressed them; modifiers are remembered for
    /// [`restore_suspended`](Self::restore_suspended) so the
    /// macro's chord state survives the paste, while 'V' stays
    /// released (see `released_held_v`).
    /// `false` = an interfering key could not be released, so it
    /// is still physically held and the chord would not mean
    /// plain paste (Ctrl+Shift+V / Ctrl+Alt+V, or the chord's
    /// own KeyUp releasing a held 'V'): the caller must abort
    /// the chord instead of firing it altered. Keys already
    /// suspended stay in `suspended` for the caller to restore;
    /// the failed key keeps its registry entry (it never went
    /// up, so there is nothing to re-press).
    fn suspend(&mut self, keys: &[i32]) -> bool {
        for &vk in keys.iter().rev() {
            if !self.host.send_key_checked(vk, KeyboardEventType::KeyUp) {
                return false;
            }
            self.playback
                .note_injected_key(vk, KeyboardEventType::KeyUp);
            if vk == 0x56 {
                self.released_held_v = true;
            } else {
                self.suspended.insert(0, vk);
            }
        }
        true
    }
    /// Re-press the suspended keys in press order. A panic leaves
    /// the not-yet-restored tail in `suspended` for the drop path.
    fn restore_suspended(&mut self) {
        let mut restored_any = false;
        let mut failed_any = false;
        while let Some(&vk) = self.suspended.first() {
            // An abort landing while an earlier key was being
            // re-pressed must not still press the remaining keys
            // (fresh key-downs after the stop); they stay
            // released, like the stop-in-gap path.
            if self.playback.is_stopped() {
                self.abandon_suspended();
                break;
            }
            self.playback
                .note_injected_key(vk, KeyboardEventType::KeyDown);
            if !self.host.send_key_checked(vk, KeyboardEventType::KeyDown) {
                // The re-press did not land: the macro's chord
                // state is lost. Drop the registry entry instead
                // of believing the key is held for the following
                // commands, and surface it once.
                self.playback
                    .note_injected_key(vk, KeyboardEventType::KeyUp);
                self.suspended.remove(0);
                failed_any = true;
                // Silent when the abort landed inside the failed
                // re-press: the macro is not continuing, so the
                // lost chord state needs no dialog, and the
                // one-time dedup slot stays for a later unstopped
                // failure.
                if !self.playback.is_stopped() {
                    self.host.queue_backend_warning(
                        WARN_PASTE_HELD_KEY_RESTORE_FAILED,
                        "PASTE/TYPE TEXT could not re-press a key the macro \
                         was holding, so it is no longer held"
                            .to_string(),
                    );
                }
                continue;
            }
            // Re-note after the injection, like `press`: a stop
            // draining the registry between the first note and the
            // injection would otherwise leave the restored key
            // physically down and untracked.
            self.playback
                .note_injected_key(vk, KeyboardEventType::KeyDown);
            self.suspended.remove(0);
            restored_any = true;
        }
        if self.released_held_v {
            self.released_held_v = false;
            failed_any = true;
            // Silent when playback stopped while the modifiers
            // were being restored (the abandon path above): the
            // macro is not continuing, so the lost hold needs no
            // dialog and the dedup slot survives.
            if !self.playback.is_stopped() {
                self.host.queue_backend_warning(
                    WARN_PASTE_HELD_KEY_RESTORE_FAILED,
                    "PASTE/TYPE TEXT released a 'V' key the macro was \
                     holding, so it is no longer held"
                        .to_string(),
                );
            }
        }
        // Every suspended key went back down: the held-key
        // restore works again, so a later failure warns anew.
        if restored_any && !failed_any {
            self.host
                .forget_backend_warning_key(WARN_PASTE_HELD_KEY_RESTORE_FAILED);
        }
    }
    /// Playback stopped mid-chord: the suspended keys stay
    /// released (re-pressing them after the stop would hold them
    /// until the finish cleanup) and the registry already noted
    /// their KeyUps.
    fn abandon_suspended(&mut self) {
        self.suspended.clear();
        self.released_held_v = false;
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
                        playback.note_chord_key(vk, KeyboardEventType::KeyUp);
                        host.forget_backend_warning_key(WARN_PASTE_RELEASE_FAILED);
                    } else {
                        // Last attempt failed too: the entry stays
                        // for the stop cleanup, and the possibly
                        // stuck key must not stay silent.
                        host.queue_backend_warning(
                            WARN_PASTE_RELEASE_FAILED,
                            "PASTE/TYPE TEXT could not release the paste \
                             shortcut key, so it may still be held"
                                .to_string(),
                        );
                    }
                }));
            }
        }
        // Suspended macro-held keys go back down on the unwind
        // path too, so playback continuing after the command
        // error keeps the macro's chord state — unless playback
        // has stopped, where they stay released like the
        // stop-in-gap path.
        for vk in std::mem::take(&mut self.suspended) {
            // Re-check per key: an abort landing while an
            // earlier key was being re-pressed must not still
            // press the remaining ones.
            if self.playback.is_stopped() {
                break;
            }
            let host = self.host;
            let playback = &mut *self.playback;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                playback.note_injected_key(vk, KeyboardEventType::KeyDown);
                if host.send_key_checked(vk, KeyboardEventType::KeyDown) {
                    // Re-note after the injection (stop-race, as
                    // in `press`/`restore_suspended`).
                    playback.note_injected_key(vk, KeyboardEventType::KeyDown);
                    host.forget_backend_warning_key(WARN_PASTE_HELD_KEY_RESTORE_FAILED);
                } else {
                    playback.note_injected_key(vk, KeyboardEventType::KeyUp);
                    if !playback.is_stopped() {
                        host.queue_backend_warning(
                            WARN_PASTE_HELD_KEY_RESTORE_FAILED,
                            "PASTE/TYPE TEXT could not re-press a key the macro \
                                 was holding, so it is no longer held"
                                .to_string(),
                        );
                    }
                }
            }));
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
    let held = playback.macro_held_injected_keys();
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
        released_held_v: false,
    };
    // A chord step the backend reports as not landed (suspend,
    // modifier or 'V' press) aborts the chord with a one-time
    // warning: firing on would type a literal "v", paste-special,
    // or paste nothing while the macro continued as if the text
    // had been pasted. Suspended keys are restored (or abandoned
    // when stopped) exactly like the normal tail.
    let chord_failed = |chord: &mut PasteChordGuard<'_>| {
        if chord.playback.is_stopped() {
            chord.abandon_suspended();
        } else {
            chord.host.queue_backend_warning(
                WARN_PASTE_CHORD_FAILED,
                "PASTE/TYPE TEXT could not send the paste shortcut, so \
                 nothing was pasted"
                    .to_string(),
            );
            chord.restore_suspended();
        }
    };
    if !chord.suspend(&suspended_keys) {
        chord_failed(&mut chord);
        return;
    }
    // The suspend releases can block (backend round trips), so a
    // stop landing inside them must not still press the paste
    // modifier afterwards — a fresh key-down after the abort.
    // The suspended keys stay released, like the stop-in-gap
    // path below.
    if chord.playback.is_stopped() {
        chord.abandon_suspended();
        return;
    }
    // Track both keys in the held-input registry like the KEYBOARD
    // command does: an abort/interrupt landing in the 100ms gaps
    // below runs the stop cleanup concurrently (or exits the
    // process outright on a signal), and its fixed modifier
    // releases cover LCONTROL/RSHIFT/LMENU only — the macOS
    // Command modifier (VK_LWIN) and the 'V' itself would stay
    // physically stuck system-wide.
    if !mod_held && !chord.press(mod_vk) {
        chord_failed(&mut chord);
        return;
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
    if !chord.press(0x56) {
        // 'V' never landed: release the modifier (unless it is
        // the macro's own held key) and surface the lost paste.
        if !mod_held {
            chord.release(mod_vk);
        }
        chord_failed(&mut chord);
        return;
    }
    // The chord landed (modifier + 'V' both went down), so a
    // later chord failure warns again instead of staying
    // latched from an earlier stretch.
    chord
        .host
        .forget_backend_warning_key(WARN_PASTE_CHORD_FAILED);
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

/// Snapshot restore for the TYPE TEXT dance, armed just
/// before the clear — the first step that overwrites the
/// clipboard — so a fault anywhere after it (the clear or
/// write landing, the contention gate, the waits and checks
/// before the paste chord, a warning queue) restores the
/// snapshot on the unwind instead of leaving the cleared
/// state or the typed text in place of the user's previous
/// contents while playback continues after the command
/// error. Every normal exit restores through
/// [`Self::restore`] and disarms; the chord fault path
/// restores itself after the post-paste wait and disarms
/// before re-raising, so the drop never restores early
/// after a paste that may have landed. The drop restore is
/// contained, so a faulting host cannot replace the
/// original error or abort the process on the unwind.
///
/// `overwrite_in_flight` marks the span where the dance's
/// own clear/write may have landed but `expected` /
/// `expected_counter` have not been re-baselined yet: the
/// changed-clipboard check in [`restore_or_warn`] would
/// read that own overwrite as a newer copy and skip the
/// restore, so a fault in that span restores
/// unconditionally. Outside it the check runs as usual,
/// keeping a newer copy made during the dance (the
/// superseded/adoption paths) instead of putting the older
/// snapshot back over it.
struct TypeTextRestoreGuard<'a> {
    snapshot: Option<ClipboardSnapshot>,
    host: &'a dyn PlatformHost,
    expected: Option<String>,
    expected_counter: Option<u64>,
    overwrite_in_flight: Cell<bool>,
}

impl TypeTextRestoreGuard<'_> {
    fn restore(&mut self) {
        if let Some(snapshot) = self.snapshot.take() {
            restore_or_warn(
                snapshot,
                self.host,
                self.expected.as_deref(),
                self.expected_counter,
            );
        }
    }
}

impl Drop for TypeTextRestoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(snapshot) = self.snapshot.take() {
            let host = self.host;
            let (expected, expected_counter) = if self.overwrite_in_flight.get() {
                (None, None)
            } else {
                (self.expected.as_deref(), self.expected_counter)
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore_or_warn(snapshot, host, expected, expected_counter);
            }));
        }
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
/// the specified `FormatException`, but the snapshot is restored first:
/// leaving the clipboard cleared destroyed the user's previous contents
/// for a command that typed nothing, where every abort/write-failure
/// path in the dance already restores.
///
/// Callers keep their own guards: TYPE TEXT returns early on empty text
/// while TYPE ENVIRONMENT pastes even an empty value (undefined and
/// defined-but-empty variables type nothing in both app and
/// compiled-runner mode) — the helper performs the full sequence
/// unconditionally.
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
    let (mut snapshot, mut baseline, mut snapshot_counter) = snapshot_with_baseline(host);
    pause_execution(300, 0, Some(&*playback));
    if playback.is_stopped() {
        return;
    }
    // A copy made during the snapshot pause is newer than the
    // snapshot: clearing now would destroy it and the restore
    // would put the older snapshot back over it, the same loss
    // the restore-time check prevents for copies made after
    // the clear. Re-read the text channel and the change
    // counter before clearing and, on positive evidence of a
    // change — the counter also sees a same-text or
    // rich-format re-copy — adopt a fresh snapshot of the
    // newer contents as the one to restore: the user
    // superseded the old contents themselves, so no warning.
    // Bounded: a clipboard that keeps changing (a sync tool, a
    // password manager clearing on a timer) must not stall the
    // typing forever; a copy landing during the last
    // re-snapshot, or in the re-check-to-clear gap, is the
    // residual race no check-then-clear sequence can close.
    // The text re-read is capped at the baseline's length, so
    // it never materializes more than the snapshot already
    // holds; a longer current text is provably a change and
    // is then read in full as the re-snapshot's baseline. The
    // counter is read after the text, closest to the clear,
    // so a copy landing between the two still moves it.
    for _ in 0..3 {
        let cap = match &baseline {
            ClipboardTextRead::Text(Some(text)) => text.len(),
            _ => MAX_CLIPBOARD_SNAPSHOT_BYTES,
        };
        let current = host.clipboard_get_text_capped(cap);
        rearm_on_clipboard_read(host, &current);
        if let ClipboardTextRead::Text(Some(text)) = &current {
            // Still the user's contents, before the clear.
            rearm_clipboard_not_integer_warnings(host, text);
        }
        let current_counter = host.clipboard_change_counter();
        if playback.is_stopped() {
            // Abort before the clear: the clipboard is still
            // untouched, whatever it now holds.
            return;
        }
        if !should_resnapshot_before_clear(
            &snapshot,
            &baseline,
            &current,
            snapshot_counter,
            current_counter,
        ) {
            break;
        }
        // Re-baseline the counter before the re-snapshot, like
        // the first snapshot, so a copy landing while it is
        // taken differs at the next re-check.
        snapshot_counter = host.clipboard_change_counter();
        baseline = if current == ClipboardTextRead::TooLarge && cap < MAX_CLIPBOARD_SNAPSHOT_BYTES {
            host.clipboard_get_text_capped(MAX_CLIPBOARD_SNAPSHOT_BYTES)
        } else {
            current
        };
        snapshot = snapshot_all_capped_with_baseline(
            host,
            MAX_CLIPBOARD_SNAPSHOT_BYTES,
            Some(baseline.clone()),
        );
        if playback.is_stopped() {
            return;
        }
    }
    // Fallible clear, failure deliberately not warned about
    // here: a failed clear is moot when the set below lands
    // (the write replaces the clipboard contents either way,
    // so the paste still gets the typed text), and when the
    // set also fails that failure warns once and the snapshot
    // restore runs. The plain clear would additionally
    // self-report on some backends — a spurious warning when
    // the set then succeeds, a duplicate when it fails — the
    // same split CLEAR CLIPBOARD uses. The result still
    // matters for the restore: it says whether the cleared
    // state is what the dance left on the clipboard, which
    // is how a newer copy made during the dance is told from
    // the dance's own contents at restore time. The change
    // counter is re-baselined immediately after each of the
    // dance's own replacements (clear, then write), which
    // move it too, so only a later move is a newer copy;
    // until one lands it stays at the snapshot-time value,
    // so a copy made while both fail is still told from the
    // pre-dance contents the restore would put back.
    let mut guard = TypeTextRestoreGuard {
        snapshot: Some(snapshot),
        host,
        expected: None,
        expected_counter: snapshot_counter,
        // The clear below is the first overwrite: a fault
        // inside it (or in the accounting right after it
        // lands) restores unconditionally, per the guard.
        overwrite_in_flight: Cell::new(true),
    };
    if host.clipboard_try_clear() {
        rearm_clipboard_write_warnings(host);
        guard.expected = Some(String::new());
        guard.expected_counter = host.clipboard_change_counter();
    }
    guard.overwrite_in_flight.set(false);
    if playback.is_stopped() {
        // The abort landed inside the clear: restore the
        // snapshot without evaluating the text producer (a date
        // format for TYPE DATE / compiled TYPE ENVIRONMENT can
        // fail, and that failure must not surface for a command
        // the user already stopped).
        guard.restore();
        return;
    }
    // The producer can fail (an invalid TYPE DATE format, or a
    // compiled TYPE ENVIRONMENT value read as one): restore the
    // snapshot before the panic propagates to the playback error
    // dialog, like the stop-in-the-clear path above, instead of
    // leaving the clipboard cleared. The restore itself is
    // contained so a faulting host cannot replace the original
    // error (or abort the process) on the unwind path.
    let text = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(text)) {
        Ok(text) => text,
        Err(payload) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                guard.restore();
            }));
            std::panic::resume_unwind(payload);
        }
    };
    if playback.is_stopped() {
        guard.restore();
        return;
    }
    // Write, then paste — guarding both gaps a newer copy
    // can land in. Between the clear and the write (the text
    // producer, the ~1 s contention gate, the 150 ms write
    // retries) a copy is still intact on the clipboard when
    // the guard re-checks before each attempt, so it is
    // adopted as the snapshot to restore instead of being
    // overwritten by the write and lost under the older
    // snapshot, exactly as the pre-clear re-check adopts a
    // copy made during the snapshot pause. Between the
    // write and the paste chord the same adoption applies:
    // pasting then would paste the user's newer copy into
    // the target instead of the typed text, so the copy is
    // adopted, the typed text written again, and only then
    // pasted. Bounded like the pre-clear loop: a clipboard
    // that keeps changing must not stall the typing forever,
    // and past the bound the latest copy is kept, nothing
    // is pasted, and both facts warn. The residual races
    // are the check-to-act gaps themselves (re-check to
    // clear above, guard to write attempt, pre-paste check
    // to chord, restore check to restore): a copy landing
    // inside one is still overwritten or pasted, which no
    // sequence without an atomic clipboard compare-and-swap
    // can close — the checks only shrink each window from
    // the dance's pauses/waits to the reads themselves.
    let mut adoptions = 0;
    loop {
        let outcome = {
            let expected = guard.expected.as_deref();
            let expected_counter = guard.expected_counter;
            let unchanged =
                || !clipboard_changed_under_dance(host, expected, &baseline, expected_counter);
            set_clipboard_value_guarded(
                &text,
                host,
                Some(&*playback),
                Some(&unchanged),
                Some(&guard.overwrite_in_flight),
            )
        };
        match outcome {
            ClipboardWrite::Written => {
                guard.expected = Some(text.clone());
                guard.expected_counter = host.clipboard_change_counter();
                guard.overwrite_in_flight.set(false);
            }
            ClipboardWrite::Failed => {
                if playback.is_stopped() {
                    guard.restore();
                    return;
                }
                // The write never landed (contention gate gave
                // up, or every retry failed), so the clipboard
                // holds the cleared state — or, when the clear
                // itself failed on the backend, whatever was
                // there before. Firing the paste chord now
                // would paste nothing or the wrong text,
                // silently. Skip the chord, restore the
                // snapshot, and surface it once (without the
                // text), like INCREMENT CLIPBOARD does.
                host.queue_backend_warning(
                    WARN_TYPE_TEXT_WRITE_FAILED,
                    "TYPE TEXT could not put the text on the clipboard, so \
                     nothing was pasted"
                        .to_string(),
                );
                guard.restore();
                return;
            }
            ClipboardWrite::Superseded => {
                if playback.is_stopped() || adoptions >= 3 {
                    if !playback.is_stopped() {
                        host.queue_backend_warning(
                            WARN_TYPE_TEXT_SUPERSEDED,
                            "TYPE TEXT pasted nothing because the clipboard \
                             kept changing while it was typing, so the \
                             newer contents were kept"
                                .to_string(),
                        );
                    }
                    guard.restore();
                    return;
                }
                adoptions += 1;
                let (adopted, adopted_baseline, adopted_counter) = snapshot_with_baseline(host);
                guard.snapshot = Some(adopted);
                baseline = adopted_baseline;
                snapshot_counter = adopted_counter;
                guard.expected = None;
                guard.expected_counter = snapshot_counter;
                if playback.is_stopped() {
                    guard.restore();
                    return;
                }
                continue;
            }
        }
        if playback.is_stopped() {
            guard.restore();
            return;
        }
        pause_execution(100, 0, Some(&*playback));
        if playback.is_stopped() {
            guard.restore();
            return;
        }
        if !clipboard_changed_under_dance(
            host,
            guard.expected.as_deref(),
            &baseline,
            guard.expected_counter,
        ) {
            break;
        }
        if adoptions >= 3 {
            host.queue_backend_warning(
                WARN_TYPE_TEXT_SUPERSEDED,
                "TYPE TEXT pasted nothing because the clipboard \
                 kept changing while it was typing, so the \
                 newer contents were kept"
                    .to_string(),
            );
            guard.restore();
            return;
        }
        adoptions += 1;
        let (adopted, adopted_baseline, adopted_counter) = snapshot_with_baseline(host);
        guard.snapshot = Some(adopted);
        baseline = adopted_baseline;
        snapshot_counter = adopted_counter;
        guard.expected = None;
        guard.expected_counter = snapshot_counter;
        if playback.is_stopped() {
            guard.restore();
            return;
        }
    }
    // The paste is about to fire with the typed text in
    // place: the dance demonstrably works again, so a later
    // superseded dance warns again instead of staying
    // latched for the host's lifetime.
    host.forget_backend_warning_key(WARN_TYPE_TEXT_SUPERSEDED);
    // A backend fault inside the chord (a panicking injection,
    // contained key releases in the chord guard) must not unwind
    // past the restore either, like the producer panic above:
    // the typed text is already on the clipboard, so skipping
    // the restore would leave the user's previous contents
    // replaced while playback continues after the command
    // error. The post-paste wait still runs first on the panic
    // path — the 'V' may have landed before the fault, and a
    // slow target must read the typed text, not the restored
    // snapshot — and the restore is contained so a faulting
    // host cannot replace the original error on the unwind path.
    let chord = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        send_control_v(host, playback);
        pause_execution(1000, 0, None);
    }));
    match chord {
        Ok(()) => guard.restore(),
        Err(payload) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pause_execution(1000, 0, None);
                guard.restore();
            }));
            std::panic::resume_unwind(payload);
        }
    }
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
    let cleared = host.clipboard_try_clear();
    if cleared {
        rearm_clipboard_write_warnings(host);
    }
    cleared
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
    let result = match clipboard_integer(host) {
        ClipboardInteger::Value(value) => value,
        skipped => {
            // The no-op itself is the specified behaviour (nothing
            // is written), but silent it reads as a hang in a
            // counter loop: surface it once, without the clipboard
            // contents — unless the user stopped playback while
            // the read was in flight, like the write-failed
            // warning below. A failed read is not a non-integer
            // clipboard (the contents were never seen), so it
            // warns under its own key instead of sending the user
            // checking contents that may well be a counter.
            if !playback.is_some_and(|p| p.is_stopped()) {
                let (key, message) = match skipped {
                    ClipboardInteger::ReadFailed => (
                        WARN_INCREMENT_READ_FAILED,
                        "INCREMENT CLIPBOARD skipped: the clipboard contents \
                         could not be read, so the counter was left unchanged",
                    ),
                    _ => (
                        WARN_INCREMENT_NOT_INTEGER,
                        "INCREMENT CLIPBOARD skipped: the clipboard does not \
                         contain an integer, so the counter was left unchanged",
                    ),
                };
                host.queue_backend_warning(key, message.to_string());
            }
            return false;
        }
    };
    let result = (result as i32).wrapping_add(value);
    // A contended clipboard (gate give-up) or a write that never
    // lands leaves the old text in place — report that instead of
    // claiming an update that did not happen, and surface it the
    // same way (unless the user stopped playback mid-write).
    let written = set_clipboard_value_stoppable(&result.to_string(), host, playback);
    if !written && !playback.is_some_and(|p| p.is_stopped()) {
        host.queue_backend_warning(
            WARN_INCREMENT_WRITE_FAILED,
            "INCREMENT CLIPBOARD could not update the clipboard, so the \
             counter was left unchanged"
                .to_string(),
        );
    }
    written
}

/// Outcome of reading the clipboard as an integer
/// ([`clipboard_integer`]). `ReadFailed` (no clipboard backend,
/// the clipboard would not open, advertised text undecodable)
/// is kept apart from `NotInteger`: the contents were never
/// seen, so reporting them as non-integer misdirects the user,
/// the same error-vs-contents split IF CLIPBOARD already makes.
pub(crate) enum ClipboardInteger {
    Value(i64),
    NotInteger,
    ReadFailed,
}

/// The clipboard parsed as an integer (INCREMENT CLIPBOARD,
/// REPEAT count from clipboard), read through the capped API:
/// only a counter is wanted, so a clipboard past
/// [`MAX_CLIPBOARD_NUMERIC_BYTES`] is refused before allocation
/// and reports [`ClipboardInteger::NotInteger`], exactly like
/// non-integer contents.
pub(crate) fn clipboard_integer(host: &dyn PlatformHost) -> ClipboardInteger {
    let parsed = match host.clipboard_get_text_capped(MAX_CLIPBOARD_NUMERIC_BYTES) {
        ClipboardTextRead::Text(Some(text)) => {
            // A landed read: the clipboard is readable again
            // (and fits this cap), so a later read failure —
            // INCREMENT, REPEAT count or IF CLIPBOARD, the
            // readers sharing this path — warns anew.
            rearm_clipboard_read_warnings(host);
            match parse_integer(&text) {
                Some(value) => ClipboardInteger::Value(value),
                None => ClipboardInteger::NotInteger,
            }
        }
        ClipboardTextRead::Text(None) => ClipboardInteger::ReadFailed,
        ClipboardTextRead::TooLarge => {
            // Oversize, but readable: the size was determined,
            // so a later read failure is a new stretch.
            rearm_clipboard_read_failed_warnings(host);
            ClipboardInteger::NotInteger
        }
    };
    if matches!(parsed, ClipboardInteger::Value(_)) {
        // The clipboard holds an integer again: a later
        // non-integer skip warns anew.
        host.forget_backend_warning_key(WARN_INCREMENT_NOT_INTEGER);
        host.forget_backend_warning_key(WARN_REPEAT_NOT_INTEGER);
    }
    parsed
}

/// Port of `ClipboardHelper.GetText` for the IF/INCREMENT commands.
/// Bounded by [`MAX_CLIPBOARD_SNAPSHOT_BYTES`]: an oversize
/// clipboard reads as `None` instead of being materialized whole.
pub fn clipboard_text(host: &dyn PlatformHost) -> Option<String> {
    let read = host.clipboard_get_text_capped(MAX_CLIPBOARD_SNAPSHOT_BYTES);
    rearm_on_clipboard_read(host, &read);
    match read {
        ClipboardTextRead::Text(text) => {
            if let Some(text) = &text {
                rearm_clipboard_not_integer_warnings(host, text);
            }
            text
        }
        ClipboardTextRead::TooLarge => None,
    }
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
///
/// The read is bounded per compare type, so evaluating the
/// condition never materializes an unbounded clipboard:
/// `Empty` needs one byte of evidence, `Equals` only as much as
/// could still normalize to the compared text (line-ending
/// normalization at most halves the clipboard, so anything past
/// twice the compared length is provably unequal), and
/// `Contains`/`GreaterThan` — which may need the whole text —
/// the snapshot cap. Past that cap those two report `false`
/// with a one-time warning instead of allocating without bound
/// (the Wayland portal already refused such reads at the same
/// size); the exact compare types stay silent, their `false`
/// is not an approximation. A failed read (`Text(None)` — no
/// clipboard backend, the clipboard would not open, an
/// advertised text format could not be fetched) is not an
/// empty clipboard — the shipped backends read empty/non-text
/// as `Some("")` — so it warns once per failure stretch
/// instead of silently evaluating as empty, which would take
/// the EMPTY / NOT-EQUALS branch (or skip the EQUALS one) as
/// if the contents had been checked; a landed read re-arms
/// it. Three outcomes are decided by the
/// compared text alone and never read at all / read only for
/// non-emptiness: `GreaterThan` against a non-numeric, `NaN`
/// or `+Infinity` compared value is `false` for every
/// clipboard, `Equals` against an empty compared text is
/// `false` for every clipboard (the non-Empty compares
/// require a non-empty clipboard, which never normalizes to
/// ""), and `Contains` with an effectively empty needle
/// (empty, or only collation-ignorable characters, which the
/// culture-sensitive search skips) is exactly "clipboard is
/// non-empty", so an oversize clipboard proves it instead of
/// failing it.
pub fn clipboard_matches(
    host: &dyn PlatformHost,
    compared_text: &str,
    compare_type: ClipboardCompareType,
) -> bool {
    clipboard_matches_stoppable(host, compared_text, compare_type, None)
}

/// [`clipboard_matches`] with a playback stop flag, for the
/// IF CLIPBOARD command: a stop landing while the read is in
/// flight suppresses the branch jump, so the read's warning
/// (oversize approximation / failed read) must stay silent too
/// instead of dialoguing the user who just aborted. The result
/// itself is unchanged; the edit-dialog Test path keeps the
/// warning through [`clipboard_matches`].
pub(crate) fn clipboard_matches_stoppable(
    host: &dyn PlatformHost,
    compared_text: &str,
    compare_type: ClipboardCompareType,
    playback: Option<&dyn PlaybackHost>,
) -> bool {
    let stopped = || playback.is_some_and(|p| p.is_stopped());
    if compare_type == ClipboardCompareType::Equals && compared_text.is_empty() {
        // Exact `false` for every clipboard (see
        // `clipboard_value_matches`): do not drain the clipboard
        // — or warn that it could not be read — for a result
        // already decided, like the GreaterThan arm below.
        return false;
    }
    if compare_type == ClipboardCompareType::GreaterThan {
        match parse_numeric(compared_text) {
            // Both sides must be numeric, and nothing is greater
            // than NaN or +Infinity: exact `false`, so do not
            // drain a huge clipboard (or warn that it was too
            // large to compare) for a result already decided.
            None => return false,
            Some(b) if b.is_nan() || b == f64::INFINITY => return false,
            Some(_) => {}
        }
    }
    // The culture-sensitive Contains search skips
    // collation-ignorable characters on both sides, so a needle
    // made only of them matches exactly like an empty needle:
    // any non-empty clipboard contains it. Reading only for
    // non-emptiness decides it without draining (or warning
    // about) an oversize clipboard.
    let effectively_empty_needle = compared_text.chars().all(is_collation_ignorable);
    let max_bytes = match compare_type {
        ClipboardCompareType::Empty => 0,
        ClipboardCompareType::Equals => compared_text.len().saturating_mul(2),
        ClipboardCompareType::Contains if effectively_empty_needle => 0,
        ClipboardCompareType::Contains | ClipboardCompareType::GreaterThan => {
            MAX_CLIPBOARD_SNAPSHOT_BYTES.max(compared_text.len())
        }
    };
    match host.clipboard_get_text_capped(max_bytes) {
        ClipboardTextRead::Text(text) => {
            if text.is_some() {
                // An in-cap read landed: a later oversize
                // clipboard or failed read (IF, INCREMENT or
                // REPEAT count — one shared read path) warns
                // again. `Text(None)` is a failed read, not
                // evidence either recovered.
                rearm_clipboard_read_warnings(host);
                if let Some(text) = &text {
                    // A landed integer clipboard also ends any
                    // not-integer stretch: a later INCREMENT /
                    // REPEAT skip warns again.
                    rearm_clipboard_not_integer_warnings(host, text);
                }
            } else if !stopped() {
                host.queue_backend_warning(
                    WARN_IF_READ_FAILED,
                    "IF CLIPBOARD could not read the clipboard \
                     contents, so the condition was evaluated as \
                     if the clipboard were empty"
                        .to_string(),
                );
            }
            clipboard_value_matches(text.as_deref(), compared_text, compare_type)
        }
        ClipboardTextRead::TooLarge => {
            // Oversize, but readable: the size was determined,
            // so a later read failure is a new stretch (the
            // too-large warning itself stays latched).
            rearm_clipboard_read_failed_warnings(host);
            // Past a zero cap the clipboard is provably
            // non-empty, which is all an effectively-empty-needle
            // Contains asks; every other oversize read is the
            // bounded approximation below.
            if compare_type == ClipboardCompareType::Contains && effectively_empty_needle {
                return true;
            }
            if !stopped()
                && matches!(
                    compare_type,
                    ClipboardCompareType::Contains | ClipboardCompareType::GreaterThan
                )
            {
                host.queue_backend_warning(
                    WARN_IF_TOO_LARGE,
                    format!(
                        "IF CLIPBOARD could not compare the clipboard \
                         contents: they are too large to read (limit \
                         {max_bytes} bytes), so the condition was \
                         treated as false"
                    ),
                );
            }
            false
        }
    }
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
        /// When set, `clipboard_try_clear` leaves this text in
        /// place instead of the cleared state — models the user
        /// copying something new while the dance is between its
        /// clear and its write/restore.
        copy_after_clear: Mutex<Option<String>>,
        /// When set, `clipboard_try_clear` first replaces the
        /// contents with this text and only then clears — a
        /// copy landing in the re-check-to-clear gap, destroyed
        /// by the clear itself.
        copy_before_clear: Mutex<Option<String>>,
        /// When set, the contention gate replaces the contents
        /// with this text once before answering — a copy made
        /// while the dance waits between its clear and write.
        copy_during_gate: Mutex<Option<String>>,
        /// When set, the first failed `clipboard_try_set_text`
        /// replaces the contents with this text once — a copy
        /// made between write retries.
        copy_on_failed_try: Mutex<Option<String>>,
        /// Like `concurrent_overwrite`, but consumed after one
        /// successful write — a single copy between the write
        /// and the paste chord.
        overwrite_once_after_write: Mutex<Option<String>>,
        /// When set, injecting 'V' KeyDown replaces the
        /// contents with this text once — a copy made after
        /// the paste chord, during the post-paste wait.
        copy_on_paste: Mutex<Option<String>>,
        reads: AtomicU64,
        /// When set, injecting the paste modifier's KeyDown flips
        /// this stop flag — an abort landing in the first 100 ms
        /// gap of the chord.
        stop_on_modifier_down: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, a capped clipboard text read flips this stop
        /// flag before answering — an abort landing while the
        /// read is in flight.
        stop_on_read: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, a checked `send_key` for this `(vk, event)`
        /// flips the stop flag — an abort landing inside the
        /// suspend/restore of a macro-held key.
        stop_on_send_key: Mutex<Option<(i32, KeyboardEventType, Arc<AtomicBool>)>>,
        /// When set, `clipboard_try_clear` flips this stop flag —
        /// an abort landing inside the dance's clear.
        stop_on_clear: Mutex<Option<Arc<AtomicBool>>>,
        /// When set, injecting 'V' KeyDown panics — a backend fault
        /// mid-chord.
        panic_on_v_down: AtomicBool,
        /// When set, the next `clipboard_try_clear` clears and
        /// then panics — a backend fault inside the clear,
        /// after it landed.
        panic_after_clear: AtomicBool,
        /// When set, `clipboard_wait_for_free` panics — a
        /// backend fault in the contention gate, after the
        /// clear already landed.
        panic_on_gate: AtomicBool,
        /// When set, the next successful
        /// `clipboard_try_set_text` stores the text and then
        /// panics — a backend fault inside the write, after
        /// it landed.
        panic_after_set_text: AtomicBool,
        /// When set, the contention gate arms a one-shot
        /// change-counter panic and then panics itself — a
        /// pre-chord fault whose unwind restore then faults
        /// in its changed-clipboard check.
        panic_counter_on_gate: AtomicBool,
        /// One-shot panic for the next change-counter read.
        panic_on_counter: AtomicBool,
        /// When set, the all-formats snapshot read panics.
        panic_on_snapshot: AtomicBool,
        /// When set, asking for the paste modifier panics —
        /// a fault in chord setup, before any key goes down.
        panic_on_shortcut_modifier: AtomicBool,
        /// VKs whose upcoming checked keybd KeyUps report failure
        /// without landing, one failure per queued entry.
        fail_keybd_up_checked: Mutex<Vec<i32>>,
        /// VKs whose upcoming checked keybd KeyDowns report failure
        /// without landing, one failure per queued entry.
        fail_keybd_down_checked: Mutex<Vec<i32>>,
        /// `(vk, event)` pairs whose upcoming checked `send_key`
        /// calls report failure without landing, one per entry.
        fail_send_key_checked: Mutex<Vec<(i32, KeyboardEventType)>>,
        /// When set, `clipboard_try_clear` fails and leaves the
        /// contents in place (the clipboard would not open).
        clear_fails: AtomicBool,
        /// When set, the fallible snapshot restore (text or
        /// formats) fails and leaves the current contents in
        /// place.
        restore_fails: AtomicBool,
        /// When set, the next fallible snapshot restore (text
        /// or formats) panics before applying anything — a
        /// backend fault inside the restore write itself.
        panic_on_restore: AtomicBool,
        /// When set, the capped all-formats snapshot reports
        /// `TooLarge` (a clipboard whose formats together pass
        /// the cap, whatever the text channel holds).
        formats_too_large: AtomicBool,
        /// When set, the capped all-formats snapshot reports
        /// `Partial` (a format could not be copied).
        formats_partial: AtomicBool,
        /// When set, every capped text read reports `TooLarge`
        /// (a clipboard past any cap the caller passes). A
        /// successful clear/write replaces those contents, so
        /// it clears the flag like a real clipboard would.
        text_too_large: AtomicBool,
        /// When set, every capped text read produces no text
        /// (`Text(None)` — no backend / the read failed), whatever
        /// `text` holds.
        snapshot_unreadable: AtomicBool,
        /// When set, the clipboard also holds non-text content
        /// (an image beside/instead of the text) that a
        /// text-only snapshot cannot retain.
        non_text_content: AtomicBool,
        /// `(key, message)` pairs that survived the warning gate
        /// in `queue_backend_warning` (mirroring the real hosts:
        /// exact repeats stay silent until re-armed).
        warnings: Mutex<Vec<(String, String)>>,
        warning_gate: Mutex<crate::host::WarningGate>,
        /// Clipboard change counter, `None` = backend without
        /// one (the default, keeping every older test on the
        /// text-only checks). When set, every clipboard
        /// replacement through this host bumps it — the dance's
        /// own clear/write/restore and a modelled user copy
        /// alike, like the real counters.
        counter: Mutex<Option<u64>>,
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
                copy_after_clear: Mutex::new(None),
                copy_before_clear: Mutex::new(None),
                copy_during_gate: Mutex::new(None),
                copy_on_failed_try: Mutex::new(None),
                overwrite_once_after_write: Mutex::new(None),
                copy_on_paste: Mutex::new(None),
                reads: AtomicU64::new(0),
                stop_on_modifier_down: Mutex::new(None),
                stop_on_read: Mutex::new(None),
                stop_on_send_key: Mutex::new(None),
                stop_on_clear: Mutex::new(None),
                panic_on_v_down: AtomicBool::new(false),
                panic_after_clear: AtomicBool::new(false),
                panic_on_gate: AtomicBool::new(false),
                panic_after_set_text: AtomicBool::new(false),
                panic_counter_on_gate: AtomicBool::new(false),
                panic_on_counter: AtomicBool::new(false),
                panic_on_snapshot: AtomicBool::new(false),
                panic_on_shortcut_modifier: AtomicBool::new(false),
                fail_keybd_up_checked: Mutex::new(Vec::new()),
                fail_keybd_down_checked: Mutex::new(Vec::new()),
                fail_send_key_checked: Mutex::new(Vec::new()),
                clear_fails: AtomicBool::new(false),
                restore_fails: AtomicBool::new(false),
                panic_on_restore: AtomicBool::new(false),
                formats_too_large: AtomicBool::new(false),
                formats_partial: AtomicBool::new(false),
                text_too_large: AtomicBool::new(false),
                snapshot_unreadable: AtomicBool::new(false),
                non_text_content: AtomicBool::new(false),
                warnings: Mutex::new(Vec::new()),
                warning_gate: Mutex::new(crate::host::WarningGate::default()),
                counter: Mutex::new(None),
            }
        }
        fn with_counter(self) -> Self {
            *self.counter.lock().unwrap() = Some(1);
            self
        }
        fn bump_counter(&self) {
            if let Some(counter) = self.counter.lock().unwrap().as_mut() {
                *counter += 1;
            }
        }
        /// A copy made outside the dance: replaces the contents
        /// (possibly with identical text — a rich-format
        /// re-copy) and moves the counter.
        fn user_copy(&self, text: &str) {
            *self.text.lock().unwrap() = text.to_string();
            self.bump_counter();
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
        fn stop_on_read(self, flag: Arc<AtomicBool>) -> Self {
            *self.stop_on_read.lock().unwrap() = Some(flag);
            self
        }
        fn stop_on_send_key(
            self,
            vk: i32,
            event: KeyboardEventType,
            flag: Arc<AtomicBool>,
        ) -> Self {
            *self.stop_on_send_key.lock().unwrap() = Some((vk, event, flag));
            self
        }
        fn stop_on_clear(self, flag: Arc<AtomicBool>) -> Self {
            *self.stop_on_clear.lock().unwrap() = Some(flag);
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
        fn panic_on_restore(self) -> Self {
            self.panic_on_restore.store(true, Ordering::Relaxed);
            self
        }
        fn formats_too_large(self) -> Self {
            self.formats_too_large.store(true, Ordering::Relaxed);
            self
        }
        fn formats_partial(self) -> Self {
            self.formats_partial.store(true, Ordering::Relaxed);
            self
        }
        fn text_too_large(self) -> Self {
            self.text_too_large.store(true, Ordering::Relaxed);
            self
        }
        fn snapshot_unreadable(self) -> Self {
            self.snapshot_unreadable.store(true, Ordering::Relaxed);
            self
        }
        fn non_text_content(self) -> Self {
            self.non_text_content.store(true, Ordering::Relaxed);
            self
        }
        fn fail_keybd_up_checked(self, vk: i32) -> Self {
            self.fail_keybd_up_checked.lock().unwrap().push(vk);
            self
        }
        fn fail_keybd_down_checked(self, vk: i32) -> Self {
            self.fail_keybd_down_checked.lock().unwrap().push(vk);
            self
        }
        fn fail_send_key_checked(self, vk: i32, event: KeyboardEventType) -> Self {
            self.fail_send_key_checked.lock().unwrap().push((vk, event));
            self
        }
        fn panic_on_v_down(self) -> Self {
            self.panic_on_v_down.store(true, Ordering::Relaxed);
            self
        }
        fn panic_after_clear(self) -> Self {
            self.panic_after_clear.store(true, Ordering::Relaxed);
            self
        }
        fn panic_on_gate(self) -> Self {
            self.panic_on_gate.store(true, Ordering::Relaxed);
            self
        }
        fn panic_after_set_text(self) -> Self {
            self.panic_after_set_text.store(true, Ordering::Relaxed);
            self
        }
        fn panic_counter_on_gate(self) -> Self {
            self.panic_counter_on_gate.store(true, Ordering::Relaxed);
            self
        }
        fn panic_on_snapshot(self) -> Self {
            self.panic_on_snapshot.store(true, Ordering::Relaxed);
            self
        }
        fn panic_on_shortcut_modifier(self) -> Self {
            self.panic_on_shortcut_modifier
                .store(true, Ordering::Relaxed);
            self
        }
        fn overwrite_after_write(self, text: &str) -> Self {
            *self.concurrent_overwrite.lock().unwrap() = Some(text.to_string());
            self
        }
        fn copy_after_clear(self, text: &str) -> Self {
            *self.copy_after_clear.lock().unwrap() = Some(text.to_string());
            self
        }
        fn copy_before_clear(self, text: &str) -> Self {
            *self.copy_before_clear.lock().unwrap() = Some(text.to_string());
            self
        }
        fn copy_during_gate(self, text: &str) -> Self {
            *self.copy_during_gate.lock().unwrap() = Some(text.to_string());
            self
        }
        fn copy_on_failed_try(self, text: &str) -> Self {
            *self.copy_on_failed_try.lock().unwrap() = Some(text.to_string());
            self
        }
        fn overwrite_once_after_write(self, text: &str) -> Self {
            *self.overwrite_once_after_write.lock().unwrap() = Some(text.to_string());
            self
        }
        fn copy_on_paste(self, text: &str) -> Self {
            *self.copy_on_paste.lock().unwrap() = Some(text.to_string());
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
        fn clipboard_get_text_capped(&self, max_bytes: usize) -> ClipboardTextRead {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if let Some(flag) = self.stop_on_read.lock().unwrap().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
            if self.text_too_large.load(Ordering::Relaxed) {
                return ClipboardTextRead::TooLarge;
            }
            if self.snapshot_unreadable.load(Ordering::Relaxed) {
                return ClipboardTextRead::Text(None);
            }
            let text = self.text.lock().unwrap().clone();
            if text.len() > max_bytes {
                ClipboardTextRead::TooLarge
            } else {
                ClipboardTextRead::Text(Some(text))
            }
        }
        fn clipboard_snapshot_formats_capped(&self, _max_bytes: usize) -> ClipboardFormatsSnapshot {
            if self.panic_on_snapshot.swap(false, Ordering::Relaxed) {
                panic!("backend fault in snapshot read");
            }
            if self.formats_too_large.load(Ordering::Relaxed) {
                self.log
                    .lock()
                    .unwrap()
                    .push("snapshot_formats".to_string());
                return ClipboardFormatsSnapshot::TooLarge;
            }
            if self.formats_partial.load(Ordering::Relaxed) {
                self.log
                    .lock()
                    .unwrap()
                    .push("snapshot_formats".to_string());
                return ClipboardFormatsSnapshot::Partial;
            }
            match self.clipboard_snapshot_formats() {
                Some(snap) => ClipboardFormatsSnapshot::Snapshot(snap),
                None => ClipboardFormatsSnapshot::Unsupported,
            }
        }
        fn clipboard_set_text(&self, text: &str) {
            self.log.lock().unwrap().push(format!("set_text({text})"));
            *self.text.lock().unwrap() = text.to_string();
            self.bump_counter();
        }
        fn clipboard_change_counter(&self) -> Option<u64> {
            if self.panic_on_counter.swap(false, Ordering::Relaxed) {
                panic!("backend fault in change-counter read");
            }
            *self.counter.lock().unwrap()
        }
        fn shortcut_modifier_vk(&self) -> i32 {
            if self
                .panic_on_shortcut_modifier
                .swap(false, Ordering::Relaxed)
            {
                panic!("backend fault in shortcut-modifier lookup");
            }
            0xA2
        }
        fn clipboard_has_non_text_content(&self) -> Option<bool> {
            Some(self.non_text_content.load(Ordering::Relaxed))
        }
        /// `SetDataObject` attempt: logs like `clipboard_set_text` (the
        /// dance tests pin that tag), returns `false` for the next
        /// `try_fails` calls, and applies `concurrent_overwrite` after a
        /// successful write.
        fn clipboard_try_set_text(&self, text: &str) -> bool {
            self.log.lock().unwrap().push(format!("set_text({text})"));
            if self.try_fails.load(Ordering::Relaxed) > 0 {
                self.try_fails.fetch_sub(1, Ordering::Relaxed);
                if let Some(other) = self.copy_on_failed_try.lock().unwrap().take() {
                    self.user_copy(&other);
                }
                return false;
            }
            self.text_too_large.store(false, Ordering::Relaxed);
            *self.text.lock().unwrap() = text.to_string();
            self.bump_counter();
            if self.panic_after_set_text.swap(false, Ordering::Relaxed) {
                panic!("backend fault after set_text landed");
            }
            if let Some(other) = self.concurrent_overwrite.lock().unwrap().clone() {
                *self.text.lock().unwrap() = other;
                self.bump_counter();
            }
            if let Some(other) = self.overwrite_once_after_write.lock().unwrap().take() {
                self.user_copy(&other);
            }
            true
        }
        fn clipboard_wait_for_free(&self) -> bool {
            if let Some(other) = self.copy_during_gate.lock().unwrap().take() {
                self.user_copy(&other);
            }
            if self.panic_counter_on_gate.swap(false, Ordering::Relaxed) {
                self.panic_on_counter.store(true, Ordering::Relaxed);
                panic!("backend fault in contention gate");
            }
            if self.panic_on_gate.swap(false, Ordering::Relaxed) {
                panic!("backend fault in contention gate");
            }
            self.gate_free.load(Ordering::Relaxed)
        }
        fn queue_backend_warning(&self, key: &str, msg: String) {
            // Mirror the real backends' warn-once gate so repeat
            // warnings in one host lifetime dedup here too.
            let claim = self
                .warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .claim(key, &msg);
            match claim {
                crate::host::WarningClaim::Show { occurrence } => {
                    let line = crate::host::warning_line(&msg, occurrence);
                    self.warnings.lock().unwrap().push((key.to_string(), line));
                }
                crate::host::WarningClaim::Duplicate => {}
                crate::host::WarningClaim::Capped { summary, .. } => {
                    if let Some(summary) = summary {
                        self.warnings
                            .lock()
                            .unwrap()
                            .push((key.to_string(), summary.to_string()));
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
        fn clipboard_clear(&self) {
            self.log.lock().unwrap().push("clear".to_string());
            self.text.lock().unwrap().clear();
            self.bump_counter();
        }
        fn clipboard_try_clear(&self) -> bool {
            self.log.lock().unwrap().push("clear".to_string());
            if let Some(flag) = self.stop_on_clear.lock().unwrap().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
            if let Some(other) = self.copy_before_clear.lock().unwrap().take() {
                self.user_copy(&other);
            }
            if self.clear_fails.load(Ordering::Relaxed) {
                return false;
            }
            self.text_too_large.store(false, Ordering::Relaxed);
            self.text.lock().unwrap().clear();
            self.bump_counter();
            if let Some(other) = self.copy_after_clear.lock().unwrap().clone() {
                *self.text.lock().unwrap() = other;
                self.bump_counter();
            }
            if self.panic_after_clear.swap(false, Ordering::Relaxed) {
                panic!("backend fault after clear landed");
            }
            true
        }
        fn clipboard_try_restore_text(&self, text: &str) -> bool {
            self.log.lock().unwrap().push(format!("set_text({text})"));
            if self.panic_on_restore.swap(false, Ordering::Relaxed) {
                panic!("backend fault in restore write");
            }
            if self.restore_fails.load(Ordering::Relaxed) {
                return false;
            }
            *self.text.lock().unwrap() = text.to_string();
            self.bump_counter();
            true
        }
        fn clipboard_try_restore_formats(&self, snapshot: Box<dyn Any + Send>) -> bool {
            self.log.lock().unwrap().push("restore_formats".to_string());
            if self.panic_on_restore.swap(false, Ordering::Relaxed) {
                panic!("backend fault in restore write");
            }
            if self.restore_fails.load(Ordering::Relaxed) {
                return false;
            }
            if let Ok(saved) = snapshot.downcast::<String>() {
                *self.text.lock().unwrap() = *saved;
            }
            self.bump_counter();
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
            // Capture the current text like a real all-formats
            // snapshot captures the current contents, so a
            // restore puts back what was there at snapshot
            // time, not whatever the clipboard holds later.
            Some(Box::new(self.text.lock().unwrap().clone()) as Box<dyn Any + Send>)
        }
        fn clipboard_restore_formats(&self, snapshot: Box<dyn Any + Send>) {
            self.log.lock().unwrap().push("restore_formats".to_string());
            if let Ok(saved) = snapshot.downcast::<String>() {
                *self.text.lock().unwrap() = *saved;
            }
            self.bump_counter();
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
            if vk == 0x56 && event == KeyboardEventType::KeyDown {
                if let Some(other) = self.copy_on_paste.lock().unwrap().take() {
                    self.user_copy(&other);
                }
            }
            if vk == 0x56
                && event == KeyboardEventType::KeyDown
                && self.panic_on_v_down.load(Ordering::Relaxed)
            {
                panic!("backend fault on V down");
            }
        }
        fn send_key_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
            if let Some((want_vk, want_event, flag)) =
                self.stop_on_send_key.lock().unwrap().as_ref()
            {
                if *want_vk == vk && *want_event == event {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            {
                let mut slot = self.fail_send_key_checked.lock().unwrap();
                if let Some(pos) = slot.iter().position(|&v| v == (vk, event)) {
                    slot.remove(pos);
                    return false;
                }
            }
            self.send_key(vk, event);
            true
        }
        fn send_keybd_event_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
            if event == KeyboardEventType::KeyDown {
                let mut slot = self.fail_keybd_down_checked.lock().unwrap();
                if let Some(pos) = slot.iter().position(|&v| v == vk) {
                    slot.remove(pos);
                    return false;
                }
            }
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
        /// Parallel to `noted_keys`: true for paste-chord notes,
        /// which the registry tracks for stop cleanup without
        /// counting them as macro-held.
        noted_chord: Vec<bool>,
    }

    impl MockPlayback {
        fn running() -> Self {
            Self {
                stopped: Arc::new(AtomicBool::new(false)),
                noted_keys: Vec::new(),
                noted_chord: Vec::new(),
            }
        }
        fn stopped() -> Self {
            Self {
                stopped: Arc::new(AtomicBool::new(true)),
                noted_keys: Vec::new(),
                noted_chord: Vec::new(),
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
            self.noted_chord.push(false);
        }
        fn note_chord_key(&mut self, vk: i32, event: KeyboardEventType) {
            self.noted_keys.push((vk, event));
            self.noted_chord.push(true);
        }
        fn held_injected_keys(&self) -> Vec<i32> {
            // Union of the macro-held and chord-held registries:
            // the same VK can sit in both at once.
            let mut held = self.held_where(|chord| !chord);
            for vk in self.held_where(|chord| chord) {
                if !held.contains(&vk) {
                    held.push(vk);
                }
            }
            held
        }
        fn macro_held_injected_keys(&self) -> Vec<i32> {
            self.held_where(|chord| !chord)
        }
    }
    impl MockPlayback {
        fn held_where(&self, include: impl Fn(bool) -> bool) -> Vec<i32> {
            let mut held: Vec<i32> = Vec::new();
            for (i, &(vk, event)) in self.noted_keys.iter().enumerate() {
                if !include(self.noted_chord[i]) {
                    continue;
                }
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
    fn type_text_producer_panic_restores_snapshot_and_repanics() {
        // Regression: the text producer runs after the clear (a
        // TYPE DATE format, or a compiled TYPE ENVIRONMENT value
        // read as one, can fail there), and its panic unwound
        // straight past the snapshot restore — the user's previous
        // clipboard contents were destroyed by a command that
        // typed nothing, unlike every abort/write-failure path in
        // the dance, which restores. The error itself must still
        // propagate for the playback error dialog.
        let host = MockHost::new(false).with_text("keep");
        let mut playback = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(
                || panic!("Input string was not in a correct format."),
                &host,
                &mut playback,
            );
        }));
        let payload = r.expect_err("producer panic must propagate");
        assert_eq!(
            payload.downcast_ref::<&str>().copied(),
            Some("Input string was not in a correct format.")
        );
        assert_eq!(
            host.entries(),
            vec!["clear".to_string(), "set_text(keep)".to_string()]
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
    }

    #[test]
    fn type_text_chord_panic_restores_snapshot_and_repanics() {
        // A backend fault inside the paste chord (here the 'V'
        // KeyDown panics after the typed text is already on the
        // clipboard) unwound straight past the snapshot restore:
        // the chord guard released the keys, but the user's
        // previous clipboard contents stayed replaced by the
        // typed text while playback continued after the command
        // error — unlike the producer-panic path above, which
        // restores. The fault itself must still propagate.
        let host = MockHost::new(false).with_text("keep").panic_on_v_down();
        let mut playback = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        }));
        assert!(r.is_err(), "chord panic must propagate");
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        let entries = host.entries();
        assert_eq!(
            entries.last().map(String::as_str),
            Some("set_text(keep)"),
            "entries {entries:?}"
        );
    }

    #[test]
    fn type_text_pre_chord_panics_restore_snapshot_and_repanic() {
        // Faults before the paste chord but after the dance
        // overwrote the clipboard — the clear landing, the
        // contention gate, the write landing — unwound past
        // the snapshot restore, leaving the cleared state or
        // the typed text where the user's previous contents
        // were while playback continued after the command
        // error. The counter is on so the dance's own
        // clear/write moving it cannot be mistaken for a
        // newer copy that blocks the restore. Each fault
        // itself must still propagate, and nothing pastes.
        for host in [
            MockHost::new(false)
                .with_text("keep")
                .with_counter()
                .panic_after_clear(),
            MockHost::new(false)
                .with_text("keep")
                .with_counter()
                .panic_on_gate(),
            MockHost::new(false)
                .with_text("keep")
                .with_counter()
                .panic_after_set_text(),
        ] {
            let mut playback = MockPlayback::running();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
            }));
            assert!(r.is_err(), "pre-chord panic must propagate");
            assert_eq!(host.text.lock().unwrap().clone(), "keep");
            let entries = host.entries();
            assert_eq!(
                entries.last().map(String::as_str),
                Some("set_text(keep)"),
                "entries {entries:?}"
            );
            assert!(
                !entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
                "nothing may paste, entries {entries:?}"
            );
        }
    }

    #[test]
    fn type_text_restore_check_fault_still_restores_and_repanics() {
        // A pre-chord fault (contention gate, after the clear
        // landed) unwinds through the restore guard, but the
        // restore's changed-clipboard check then faults itself
        // (change-counter read): the check panic was contained
        // by the guard's drop, so the restore write never ran
        // and the cleared state stayed where the user's
        // previous contents were. A faulting check is no
        // positive evidence of a newer copy — like an
        // unreadable read, it must not sacrifice the snapshot.
        // The original gate fault must still propagate.
        let host = MockHost::new(false)
            .with_text("keep")
            .with_counter()
            .panic_counter_on_gate();
        let mut playback = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        }));
        let payload = r.expect_err("gate panic must propagate");
        assert_eq!(
            payload.downcast_ref::<&str>().copied(),
            Some("backend fault in contention gate")
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert_eq!(
            host.entries().last().map(String::as_str),
            Some("set_text(keep)"),
            "entries {:?}",
            host.entries()
        );
    }

    #[test]
    fn type_text_snapshot_read_panic_leaves_clipboard_untouched() {
        // A fault during the snapshot read happens before the
        // dance overwrites anything: nothing to restore, and
        // no clear/write may be issued on the unwind.
        let host = MockHost::new(false).with_text("keep").panic_on_snapshot();
        let mut playback = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        }));
        assert!(r.is_err(), "snapshot panic must propagate");
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
    }

    #[test]
    fn type_text_chord_setup_panic_restores_snapshot_and_repanics() {
        // A fault in paste-chord setup (modifier lookup, before
        // any key goes down) with the typed text already on the
        // clipboard must still restore the snapshot.
        let host = MockHost::new(false)
            .with_text("keep")
            .panic_on_shortcut_modifier();
        let mut playback = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        }));
        assert!(r.is_err(), "chord-setup panic must propagate");
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert_eq!(
            host.entries().last().map(String::as_str),
            Some("set_text(keep)"),
            "entries {:?}",
            host.entries()
        );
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
    fn type_text_restore_write_panic_warns_instead_of_propagating() {
        // A backend fault inside the restore write itself (not
        // a `false` return) unwound straight out of the dance
        // on the normal path: the paste had already landed, so
        // a successful TYPE TEXT turned into a command error,
        // the typed text stayed on the clipboard, and no
        // restore-failed warning was queued. The fault is a
        // failed restore like any other: contain it, keep the
        // typed text where the fault left it, warn once —
        // for the text restore, the all-formats restore
        // (whose snapshot the fault consumes), and the
        // oversize snapshot's fallback-text restore (which
        // warns under its snapshot-loss key).
        for (host, key) in [
            (
                MockHost::new(false).with_text("keep").panic_on_restore(),
                "type-text-clipboard-restore-failed",
            ),
            (
                MockHost::new(true).with_text("keep").panic_on_restore(),
                "type-text-clipboard-restore-failed",
            ),
            (
                MockHost::new(true)
                    .with_text("keep")
                    .formats_too_large()
                    .panic_on_restore(),
                "type-text-clipboard-snapshot-too-large",
            ),
        ] {
            let mut playback = MockPlayback::running();
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
            let entries = host.entries();
            assert!(
                entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
                "paste chord must fire: {entries:?}"
            );
            assert_eq!(host.text.lock().unwrap().clone(), "typed");
            let warnings = host.warnings();
            assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
            assert_eq!(warnings[0].0, key);
            assert!(!warnings[0].1.contains("typed"));
            assert!(!warnings[0].1.contains("keep"));
        }
    }

    #[test]
    fn type_text_restore_write_panic_does_not_mask_original_fault() {
        // Double fault: the text producer panics after the
        // clear, and the restore write on the unwind path
        // faults too. The restore fault was contained by the
        // producer path's catch, so the original error
        // propagated — but the loss was silent: the cleared
        // state stayed and no restore-failed warning queued.
        // The original fault must still propagate unchanged,
        // and the failed restore must warn.
        let host = MockHost::new(false).with_text("keep").panic_on_restore();
        let mut playback = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| panic!("producer boom"), &host, &mut playback);
        }));
        let payload = r.expect_err("producer panic must propagate");
        assert_eq!(
            payload.downcast_ref::<&str>().copied(),
            Some("producer boom")
        );
        assert_eq!(host.text.lock().unwrap().clone(), "");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-restore-failed");
    }

    #[test]
    fn clipboard_warnings_outside_snapshot_rearm_after_success() {
        // The clipboard warnings outside snapshot/restore used
        // to latch for the host's whole lifetime: a second
        // failure after the operation had demonstrably worked
        // again stayed silent. Each now warns once per failure
        // stretch and re-arms on the corresponding success.
        let keys = |host: &MockHost| host.warnings().into_iter().map(|w| w.0).collect::<Vec<_>>();

        // INCREMENT not-integer: repeat stays silent, an
        // integer clipboard re-arms, the next skip warns again
        // (as a distinct occurrence line).
        let host = MockHost::new(false).with_text("abc");
        assert!(!increment_clipboard(1, &host));
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host), vec![WARN_INCREMENT_NOT_INTEGER]);
        *host.text.lock().unwrap() = "41".to_string();
        assert!(increment_clipboard(1, &host));
        *host.text.lock().unwrap() = "abc".to_string();
        assert!(!increment_clipboard(1, &host));
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 2, "warnings {warnings:?}");
        assert_ne!(warnings[0].1, warnings[1].1);

        // Write-failed (shared TYPE TEXT / INCREMENT / SET
        // path): a landed write re-arms all three keys.
        let host = MockHost::new(false).with_text("41").contended();
        assert!(!increment_clipboard(1, &host));
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host), vec![WARN_INCREMENT_WRITE_FAILED]);
        host.gate_free.store(true, Ordering::Relaxed);
        assert!(set_clipboard_value("42", &host));
        host.gate_free.store(false, Ordering::Relaxed);
        *host.text.lock().unwrap() = "41".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(
            keys(&host),
            vec![WARN_INCREMENT_WRITE_FAILED, WARN_INCREMENT_WRITE_FAILED]
        );

        // IF CLIPBOARD too-large: an in-cap read re-arms.
        let host = MockHost::new(false).with_text("hello").text_too_large();
        assert!(!clipboard_matches(
            &host,
            "hell",
            ClipboardCompareType::Contains
        ));
        assert!(!clipboard_matches(
            &host,
            "hell",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE]);
        host.text_too_large.store(false, Ordering::Relaxed);
        assert!(clipboard_matches(
            &host,
            "hell",
            ClipboardCompareType::Contains
        ));
        host.text_too_large.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "hell",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE, WARN_IF_TOO_LARGE]);

        // Paste chord: a landed chord re-arms the failure.
        let host = MockHost::new(false).fail_keybd_down_checked(162);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        host.fail_keybd_down_checked.lock().unwrap().push(162);
        paste(&host, &mut playback);
        assert_eq!(keys(&host), vec![WARN_PASTE_CHORD_FAILED]);
        paste(&host, &mut playback);
        host.fail_keybd_down_checked.lock().unwrap().push(162);
        paste(&host, &mut playback);
        assert_eq!(
            keys(&host),
            vec![WARN_PASTE_CHORD_FAILED, WARN_PASTE_CHORD_FAILED]
        );

        // Held-key restore: a clean re-press re-arms.
        let host = MockHost::new(false).fail_send_key_checked(161, KeyboardEventType::KeyDown);
        let mut playback = MockPlayback::running();
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        assert_eq!(keys(&host), vec![WARN_PASTE_HELD_KEY_RESTORE_FAILED]);
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        host.fail_send_key_checked
            .lock()
            .unwrap()
            .push((161, KeyboardEventType::KeyDown));
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        assert_eq!(
            keys(&host),
            vec![
                WARN_PASTE_HELD_KEY_RESTORE_FAILED,
                WARN_PASTE_HELD_KEY_RESTORE_FAILED
            ]
        );

        // Chord release: a clean release re-arms the stuck-key
        // warning (two failed 'V' KeyUps: the chord's own
        // release and the drop retry). The stuck chord 'V' left
        // in the registry is not macro-held state, so the clean
        // paste below presses/releases it as its own key and
        // must not also warn that a macro-held 'V' was lost.
        let host = MockHost::new(false)
            .fail_keybd_up_checked(86)
            .fail_keybd_up_checked(86);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert_eq!(keys(&host), vec![WARN_PASTE_RELEASE_FAILED]);
        paste(&host, &mut playback);
        host.fail_keybd_up_checked.lock().unwrap().extend([86, 86]);
        paste(&host, &mut playback);
        assert_eq!(
            keys(&host),
            vec![WARN_PASTE_RELEASE_FAILED, WARN_PASTE_RELEASE_FAILED]
        );
    }

    #[test]
    fn lost_clipboard_warning_rearms_after_successful_restore() {
        // A lost clipboard warns once per failure stretch: an
        // immediate repeat (a TYPE TEXT loop) stays silent, but
        // after a dance whose snapshot restore lands cleanly the
        // clipboard demonstrably works again, so a later loss —
        // of whatever the user copied since — is new information
        // and must warn again instead of staying silent for the
        // host's whole lifetime. The repeat line must differ
        // from the first, or the GUI's seen-warning set would
        // swallow the re-queued identical text.
        let host = MockHost::new(false).with_text("keep").restore_fails();
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        assert_eq!(host.warnings().len(), 1, "warnings {:?}", host.warnings());
        // Recovery: a restore that lands re-arms the warning.
        host.restore_fails.store(false, Ordering::Relaxed);
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        assert_eq!(host.warnings().len(), 1, "warnings {:?}", host.warnings());
        // A different cause is not latched by the restore-failed
        // warning: each loss kind warns on its own first time.
        restore_or_warn(
            ClipboardSnapshot::TooLarge {
                fallback_text: None,
            },
            &host,
            None,
            None,
        );
        restore_or_warn(
            ClipboardSnapshot::Incomplete {
                fallback_text: None,
            },
            &host,
            None,
            None,
        );
        restore_or_warn(ClipboardSnapshot::Text(None), &host, None, None);
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-restore-failed".to_string(),
                "type-text-clipboard-snapshot-too-large".to_string(),
                "type-text-clipboard-snapshot-incomplete".to_string(),
                "type-text-clipboard-snapshot-unreadable".to_string(),
            ]
        );
        // The next successful restore re-arms every loss kind:
        // a second too-large loss and a second failed restore
        // both warn again, as distinct occurrence lines.
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        restore_or_warn(
            ClipboardSnapshot::TooLarge {
                fallback_text: None,
            },
            &host,
            None,
            None,
        );
        host.restore_fails.store(true, Ordering::Relaxed);
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 6, "warnings {warnings:?}");
        assert_eq!(warnings[4].0, "type-text-clipboard-snapshot-too-large");
        assert!(
            warnings[4].1.contains("occurrence 2"),
            "repeat must be a distinct line: {warnings:?}"
        );
        assert_eq!(warnings[5].0, "type-text-clipboard-restore-failed");
        assert!(
            warnings[5].1.contains("occurrence 2"),
            "repeat must be a distinct line: {warnings:?}"
        );
        assert_ne!(warnings[0].1, warnings[5].1);
    }

    #[test]
    fn clipboard_read_and_restore_success_rearm_related_warnings() {
        // The read-failed warnings (IF CLIPBOARD, INCREMENT
        // CLIPBOARD, REPEAT count) share one text-read path, but
        // each used to re-arm only on its own reader's success:
        // a read failure, an intervening successful read by a
        // sibling command, then a second failure stayed latched
        // silent even though the clipboard had demonstrably been
        // readable in between. Likewise a landed TYPE TEXT
        // restore is a clipboard write, but it re-armed only the
        // loss warnings, not the write/clear failure warnings.
        let keys = |host: &MockHost| host.warnings().into_iter().map(|w| w.0).collect::<Vec<_>>();

        // IF read-failed re-armed by a landed integer read.
        let host = MockHost::new(false).with_text("41").snapshot_unreadable();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_READ_FAILED]);
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        assert!(matches!(
            clipboard_integer(&host),
            ClipboardInteger::Value(41)
        ));
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_READ_FAILED, WARN_IF_READ_FAILED]);

        // INCREMENT read-failed re-armed by a landed IF read.
        let host = MockHost::new(false).with_text("41").snapshot_unreadable();
        assert!(!increment_clipboard(1, &host));
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host), vec![WARN_INCREMENT_READ_FAILED]);
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        assert!(clipboard_matches(&host, "41", ClipboardCompareType::Equals));
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!increment_clipboard(1, &host));
        assert_eq!(
            keys(&host),
            vec![WARN_INCREMENT_READ_FAILED, WARN_INCREMENT_READ_FAILED]
        );

        // IF too-large re-armed by a landed integer read (its
        // 64 KiB cap is far under the IF cap, so the clipboard
        // provably fits again).
        let host = MockHost::new(false).with_text("41").text_too_large();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE]);
        host.text_too_large.store(false, Ordering::Relaxed);
        assert!(matches!(
            clipboard_integer(&host),
            ClipboardInteger::Value(41)
        ));
        host.text_too_large.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE, WARN_IF_TOO_LARGE]);

        // An oversize read still proves the clipboard readable
        // (its size was determined), so it re-arms the
        // read-failed warning without re-arming too-large.
        let host = MockHost::new(false).with_text("41").snapshot_unreadable();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_READ_FAILED]);
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        host.text_too_large.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        host.text_too_large.store(false, Ordering::Relaxed);
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(
            keys(&host),
            vec![WARN_IF_READ_FAILED, WARN_IF_TOO_LARGE, WARN_IF_READ_FAILED]
        );

        // A landed restore re-arms the write-failed warnings:
        // the restore write landing proves the clipboard
        // writable again, like a landed SET/CLEAR.
        let host = MockHost::new(false).with_text("41").contended();
        assert!(!increment_clipboard(1, &host));
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host), vec![WARN_INCREMENT_WRITE_FAILED]);
        restore_or_warn(
            ClipboardSnapshot::Text(Some("41".into())),
            &host,
            None,
            None,
        );
        assert!(!increment_clipboard(1, &host));
        assert_eq!(
            keys(&host),
            vec![WARN_INCREMENT_WRITE_FAILED, WARN_INCREMENT_WRITE_FAILED]
        );

        // Deliberate asymmetry: a landed SET does NOT re-arm
        // the restore-failed loss warning. The TYPE TEXT
        // dance's own clear/write land before every restore,
        // so re-arming there would warn on every iteration of
        // a loop whose restore persistently fails; only a
        // clean restore re-arms the loss warnings.
        let host = MockHost::new(false).with_text("keep").restore_fails();
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        assert!(set_clipboard_value("other", &host));
        restore_or_warn(ClipboardSnapshot::Text(Some("keep".into())), &host, None, None);
        assert_eq!(keys(&host), vec!["type-text-clipboard-restore-failed"]);
    }

    #[test]
    fn clipboard_not_integer_warnings_rearm_on_landed_integer_reads() {
        // The not-integer warnings re-armed only when
        // INCREMENT/REPEAT's own integer read parsed a value.
        // A landed IF CLIPBOARD read (or TYPE TEXT snapshot
        // baseline) that provably saw an integer clipboard in
        // between did not re-arm them, so the next non-integer
        // skip stayed latched silent even though the clipboard
        // had held a counter again since the first warning.
        let keys = |host: &MockHost| host.warnings().into_iter().map(|w| w.0).collect::<Vec<_>>();

        // IF CLIPBOARD landing on an integer re-arms both
        // not-integer keys (REPEAT queues its key the same
        // way); landing on non-integer text does not, so a
        // loop over non-integer contents still warns once.
        let host = MockHost::new(false).with_text("abc");
        assert!(!increment_clipboard(1, &host));
        host.queue_backend_warning(WARN_REPEAT_NOT_INTEGER, "repeat".to_string());
        host.queue_backend_warning(WARN_REPEAT_NOT_INTEGER, "repeat".to_string());
        assert_eq!(
            keys(&host),
            vec![WARN_INCREMENT_NOT_INTEGER, WARN_REPEAT_NOT_INTEGER]
        );
        *host.text.lock().unwrap() = "41".to_string();
        assert!(clipboard_matches(&host, "41", ClipboardCompareType::Equals));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        host.queue_backend_warning(WARN_REPEAT_NOT_INTEGER, "repeat".to_string());
        assert_eq!(
            keys(&host),
            vec![
                WARN_INCREMENT_NOT_INTEGER,
                WARN_REPEAT_NOT_INTEGER,
                WARN_INCREMENT_NOT_INTEGER,
                WARN_REPEAT_NOT_INTEGER,
            ]
        );
        *host.text.lock().unwrap() = "hello".to_string();
        assert!(clipboard_matches(
            &host,
            "hell",
            ClipboardCompareType::Contains
        ));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host).len(), 4, "warnings {:?}", host.warnings());

        // A TYPE TEXT snapshot baseline landing on an integer
        // re-arms likewise; a non-integer baseline does not.
        let host = MockHost::new(false).with_text("abc");
        assert!(!increment_clipboard(1, &host));
        *host.text.lock().unwrap() = "41".to_string();
        let _ = snapshot_with_baseline(&host);
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(
            keys(&host),
            vec![WARN_INCREMENT_NOT_INTEGER, WARN_INCREMENT_NOT_INTEGER]
        );
        *host.text.lock().unwrap() = "hello".to_string();
        let _ = snapshot_with_baseline(&host);
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host).len(), 2, "warnings {:?}", host.warnings());
    }

    #[test]
    fn clipboard_text_and_dance_rechecks_rearm_read_warnings() {
        // `clipboard_text` and the TYPE TEXT dance's internal
        // re-check reads landed without re-arming anything: a
        // read that provably saw a readable (or integer)
        // clipboard left the read-failed / too-large /
        // not-integer warnings latched, so the next failure
        // after that intervening success stayed silent. The
        // dance's own typed text is the exception for
        // not-integer: re-arming on it would warn on every
        // iteration of a TYPE-an-integer / INCREMENT loop,
        // the same asymmetry a landed SET already has.
        let keys = |host: &MockHost| host.warnings().into_iter().map(|w| w.0).collect::<Vec<_>>();

        // clipboard_text landing on an integer re-arms both
        // not-integer keys; landing on non-integer text does
        // not.
        let host = MockHost::new(false).with_text("abc");
        assert!(!increment_clipboard(1, &host));
        host.queue_backend_warning(WARN_REPEAT_NOT_INTEGER, "repeat".to_string());
        *host.text.lock().unwrap() = "41".to_string();
        assert_eq!(clipboard_text(&host).as_deref(), Some("41"));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        host.queue_backend_warning(WARN_REPEAT_NOT_INTEGER, "repeat".to_string());
        assert_eq!(
            keys(&host),
            vec![
                WARN_INCREMENT_NOT_INTEGER,
                WARN_REPEAT_NOT_INTEGER,
                WARN_INCREMENT_NOT_INTEGER,
                WARN_REPEAT_NOT_INTEGER,
            ]
        );
        *host.text.lock().unwrap() = "hello".to_string();
        assert_eq!(clipboard_text(&host).as_deref(), Some("hello"));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host).len(), 4, "warnings {:?}", host.warnings());

        // clipboard_text landing re-arms read-failed and
        // too-large; an oversize clipboard_text read re-arms
        // read-failed only.
        let host = MockHost::new(false).with_text("41").snapshot_unreadable();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_READ_FAILED]);
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        assert_eq!(clipboard_text(&host).as_deref(), Some("41"));
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_READ_FAILED, WARN_IF_READ_FAILED]);

        let host = MockHost::new(false).with_text("41").text_too_large();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE]);
        // Oversize outcome: readable, so read-failed re-arms,
        // but too-large itself stays latched.
        assert_eq!(clipboard_text(&host), None);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE]);
        host.text_too_large.store(false, Ordering::Relaxed);
        assert_eq!(clipboard_text(&host).as_deref(), Some("41"));
        host.text_too_large.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE, WARN_IF_TOO_LARGE]);

        // A landed TYPE TEXT snapshot baseline re-arms the
        // read-failed and too-large warnings, not only
        // not-integer.
        let host = MockHost::new(false).with_text("41").snapshot_unreadable();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        let _ = snapshot_with_baseline(&host);
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_READ_FAILED, WARN_IF_READ_FAILED]);

        let host = MockHost::new(false).with_text("41").text_too_large();
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        host.text_too_large.store(false, Ordering::Relaxed);
        let _ = snapshot_with_baseline(&host);
        host.text_too_large.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(
            &host,
            "41",
            ClipboardCompareType::Contains
        ));
        assert_eq!(keys(&host), vec![WARN_IF_TOO_LARGE, WARN_IF_TOO_LARGE]);

        // Dance re-checks: a newer integer copy seen by the
        // changed checks re-arms not-integer; the dance's own
        // typed integer and a newer non-integer copy do not.
        let host = MockHost::new(false).with_text("abc");
        assert!(!increment_clipboard(1, &host));
        *host.text.lock().unwrap() = "41".to_string();
        assert!(clipboard_changed_since(&host, "hello"));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(
            keys(&host),
            vec![WARN_INCREMENT_NOT_INTEGER, WARN_INCREMENT_NOT_INTEGER]
        );
        // Own typed text: unchanged, and no re-arm.
        *host.text.lock().unwrap() = "41".to_string();
        assert!(!clipboard_changed_since(&host, "41"));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host).len(), 2, "warnings {:?}", host.warnings());
        // Newer non-integer copy: changed, but no re-arm.
        *host.text.lock().unwrap() = "hello".to_string();
        assert!(clipboard_changed_since(&host, "typed"));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host).len(), 2, "warnings {:?}", host.warnings());
        // The no-expected-state branch (clear never landed /
        // adopted snapshot) likewise sees the user's integer.
        *host.text.lock().unwrap() = "41".to_string();
        assert!(clipboard_changed_under_dance(
            &host,
            None,
            &ClipboardTextRead::Text(Some("abc".to_string())),
            None,
        ));
        *host.text.lock().unwrap() = "xyz".to_string();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(keys(&host).len(), 3, "warnings {:?}", host.warnings());
    }

    #[test]
    fn external_clipboard_read_rearms_read_warnings_like_internal_reads() {
        // The editor's paste / copy read-back reads (UI crate)
        // go through `rearm_clipboard_warnings_after_read`: it
        // must mirror the internal readers exactly, including
        // the anti-spam asymmetries — a non-integer read and
        // the caller's own landed text re-arm no not-integer
        // warning, an oversize read re-arms read-failed only,
        // and a failed read re-arms nothing.
        let keys = |host: &MockHost| host.warnings().into_iter().map(|w| w.0).collect::<Vec<_>>();
        let all = [
            WARN_INCREMENT_READ_FAILED,
            WARN_REPEAT_READ_FAILED,
            WARN_IF_READ_FAILED,
            WARN_IF_TOO_LARGE,
            WARN_INCREMENT_NOT_INTEGER,
            WARN_REPEAT_NOT_INTEGER,
        ];
        // Queue every warning once, run the read outcome, then
        // queue every warning again: exactly the re-armed keys
        // appear twice.
        let rearmed = |read: &ClipboardTextRead, own_contents: bool| {
            let host = MockHost::new(false);
            for key in all {
                host.queue_backend_warning(key, "w".to_string());
            }
            rearm_clipboard_warnings_after_read(&host, read, own_contents);
            for key in all {
                host.queue_backend_warning(key, "w".to_string());
            }
            let mut twice: Vec<&str> = all
                .into_iter()
                .filter(|key| keys(&host).iter().filter(|k| k == key).count() == 2)
                .collect();
            twice.sort_unstable();
            twice
        };
        let mut landed = vec![
            WARN_IF_READ_FAILED,
            WARN_INCREMENT_READ_FAILED,
            WARN_REPEAT_READ_FAILED,
            WARN_IF_TOO_LARGE,
        ];
        landed.sort_unstable();
        let mut landed_integer = landed.clone();
        landed_integer.extend([WARN_INCREMENT_NOT_INTEGER, WARN_REPEAT_NOT_INTEGER]);
        landed_integer.sort_unstable();

        // User's integer contents: everything re-arms.
        assert_eq!(
            rearmed(&ClipboardTextRead::Text(Some("41".to_string())), false),
            landed_integer
        );
        // User's non-integer contents: no not-integer re-arm.
        assert_eq!(
            rearmed(&ClipboardTextRead::Text(Some("hello".to_string())), false),
            landed
        );
        // Caller's own landed integer: no not-integer re-arm.
        assert_eq!(
            rearmed(&ClipboardTextRead::Text(Some("41".to_string())), true),
            landed
        );
        // Oversize: read-failed only.
        let mut oversize = vec![
            WARN_IF_READ_FAILED,
            WARN_INCREMENT_READ_FAILED,
            WARN_REPEAT_READ_FAILED,
        ];
        oversize.sort_unstable();
        assert_eq!(rearmed(&ClipboardTextRead::TooLarge, false), oversize);
        // Failed read: nothing.
        assert!(rearmed(&ClipboardTextRead::Text(None), false).is_empty());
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
    fn paste_stuck_chord_modifier_is_not_macro_held() {
        // A chord modifier whose release and drop retry both
        // failed stays in the held registry for the stop
        // cleanup, but it is not a key the macro is holding:
        // the next paste must press and release it as its own
        // chord key (unsticking it), not leave it down as
        // macro-owned state the way a genuinely macro-held
        // paste modifier is left alone.
        let host = MockHost::new(false)
            .fail_keybd_up_checked(162)
            .fail_keybd_up_checked(162);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert_eq!(playback.held_injected_keys(), vec![162]);
        assert!(playback.macro_held_injected_keys().is_empty());
        paste(&host, &mut playback);
        let mut expected = vec![
            "keybd_event(162,KeyDown)".to_string(),
            "keybd_event(86,KeyDown)".to_string(),
            "keybd_event(86,KeyUp)".to_string(),
        ];
        expected.extend(ctrl_v_keys());
        assert_eq!(host.entries(), expected);
        assert!(playback.held_injected_keys().is_empty());
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(keys, vec![WARN_PASTE_RELEASE_FAILED]);
    }

    /// A host tracking held keys through only the original
    /// `note_injected_key`/`held_injected_keys` pair, relying on
    /// the trait defaults for the chord/macro-held split.
    struct LegacyPlayback {
        held: Vec<i32>,
    }

    impl PlaybackHost for LegacyPlayback {
        fn is_stopped(&self) -> bool {
            false
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {}
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
        fn note_injected_key(&mut self, vk: i32, event: KeyboardEventType) {
            match event {
                KeyboardEventType::KeyDown => {
                    if !self.held.contains(&vk) {
                        self.held.push(vk);
                    }
                }
                KeyboardEventType::KeyUp => self.held.retain(|&h| h != vk),
                KeyboardEventType::KeyPress => {}
            }
        }
        fn held_injected_keys(&self) -> Vec<i32> {
            self.held.clone()
        }
    }

    #[test]
    fn paste_stuck_chord_modifier_not_macro_held_for_default_host() {
        // Same stuck-modifier sequence as
        // `paste_stuck_chord_modifier_is_not_macro_held`, but on a
        // host that only implements the original held-key pair:
        // the trait defaults must not note the chord modifier
        // into that single registry, or the next paste reads it
        // back as macro-held and leaves it down (corrupting every
        // following keystroke) instead of pressing and releasing
        // it as its own chord key.
        let host = MockHost::new(false)
            .fail_keybd_up_checked(162)
            .fail_keybd_up_checked(162);
        let mut playback = LegacyPlayback { held: Vec::new() };
        paste(&host, &mut playback);
        assert!(playback.macro_held_injected_keys().is_empty());
        paste(&host, &mut playback);
        let mut expected = vec![
            "keybd_event(162,KeyDown)".to_string(),
            "keybd_event(86,KeyDown)".to_string(),
            "keybd_event(86,KeyUp)".to_string(),
        ];
        expected.extend(ctrl_v_keys());
        assert_eq!(host.entries(), expected);
        assert!(playback.held_injected_keys().is_empty());
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(keys, vec![WARN_PASTE_RELEASE_FAILED]);
    }

    #[test]
    fn paste_suspends_macro_held_shift_for_default_host() {
        // The default-host split must not lose genuine macro-held
        // state: a Shift noted through `note_injected_key` is
        // still suspended for the chord and restored after it.
        let host = MockHost::new(false);
        let mut playback = LegacyPlayback { held: Vec::new() };
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let mut expected = vec!["key(161,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        expected.push("key(161,KeyDown)".to_string());
        assert_eq!(host.entries(), expected);
        assert_eq!(playback.held_injected_keys(), vec![161]);
        assert!(host.warnings().is_empty());
    }

    #[test]
    fn paste_modifier_press_failure_does_not_type_v_and_warns() {
        // The modifier KeyDown reports not landed (e.g. the
        // injection was blocked): pressing 'V' anyway would type a
        // literal "v" into the target instead of pasting, and
        // carrying on silently would leave the macro believing the
        // text was pasted. The chord must abort before 'V', warn
        // once, and leave the registry balanced.
        let host = MockHost::new(false).fail_keybd_down_checked(162);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
        assert!(playback.held_injected_keys().is_empty());
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "paste-chord-failed");
    }

    #[test]
    fn paste_v_press_failure_releases_modifier_and_warns() {
        // 'V' KeyDown reports not landed: nothing was pasted, so
        // the modifier must still be released and the failure
        // surfaced once instead of the macro continuing as if the
        // paste had happened.
        let host = MockHost::new(false).fail_keybd_down_checked(86);
        let mut playback = MockPlayback::running();
        paste(&host, &mut playback);
        assert_eq!(
            host.entries(),
            vec![
                "keybd_event(162,KeyDown)".to_string(),
                "keybd_event(162,KeyUp)".to_string(),
            ]
        );
        assert!(playback.held_injected_keys().is_empty());
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "paste-chord-failed");
    }

    #[test]
    fn paste_suspend_failure_aborts_chord_and_warns() {
        // A macro-held Shift that cannot be released for the chord
        // would turn Ctrl+V into Ctrl+Shift+V (paste-special or
        // nothing): abort before the chord, warn once, and keep
        // Shift registered as held (it never went up).
        let host = MockHost::new(false).fail_send_key_checked(161, KeyboardEventType::KeyUp);
        let mut playback = MockPlayback::running();
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
        assert_eq!(playback.held_injected_keys(), vec![161]);
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "paste-chord-failed");
    }

    #[test]
    fn paste_restore_suspended_failure_warns_and_unregisters() {
        // Re-pressing the suspended Shift after the chord reports
        // not landed: the macro's chord state is lost, so warn
        // once and drop the registry entry instead of believing
        // Shift is still held for the following commands.
        let host = MockHost::new(false).fail_send_key_checked(161, KeyboardEventType::KeyDown);
        let mut playback = MockPlayback::running();
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let mut expected = vec!["key(161,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        assert_eq!(host.entries(), expected);
        assert!(playback.held_injected_keys().is_empty());
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "paste-chord-held-key-restore-failed");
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
        // suspended (reverse press order) around a plain Ctrl+V;
        // only the Alt is restored afterwards — re-pressing 'V'
        // under it would fire Alt+V in the target (see
        // `paste_held_v_is_not_repressed_after_chord`).
        let host = MockHost::new(false);
        let mut playback = MockPlayback::running();
        playback.note_injected_key(164, KeyboardEventType::KeyDown);
        playback.note_injected_key(86, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let mut expected = vec!["key(86,KeyUp)".to_string(), "key(164,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        expected.push("key(164,KeyDown)".to_string());
        assert_eq!(host.entries(), expected);
        assert_eq!(playback.held_injected_keys(), vec![164]);
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, WARN_PASTE_HELD_KEY_RESTORE_FAILED);
    }

    #[test]
    fn paste_held_v_is_not_repressed_after_chord() {
        // A macro holding 'V' around TYPE TEXT/PASTE: suspending it
        // for the chord and re-pressing it afterwards is a fresh
        // 'V' key-down in the target — a literal "v" when bare,
        // a second paste under a held paste modifier, Alt+V /
        // Win+V under those. Unlike a modifier, 'V' cannot be
        // re-pressed silently, so it stays released (the macro's
        // later KeyUp is a harmless extra release) and the lost
        // hold warns once instead of typing into the target.
        for held in [vec![86], vec![162, 86]] {
            let host = MockHost::new(false);
            let mut playback = MockPlayback::running();
            for &vk in &held {
                playback.note_injected_key(vk, KeyboardEventType::KeyDown);
            }
            paste(&host, &mut playback);
            let mut expected = vec!["key(86,KeyUp)".to_string()];
            if held.contains(&162) {
                // Paste modifier already held: only 'V' is pressed.
                expected.push("keybd_event(86,KeyDown)".to_string());
                expected.push("keybd_event(86,KeyUp)".to_string());
            } else {
                expected.extend(ctrl_v_keys());
            }
            assert_eq!(host.entries(), expected, "held {held:?}");
            assert_eq!(
                playback.held_injected_keys(),
                held.iter()
                    .copied()
                    .filter(|&vk| vk != 86)
                    .collect::<Vec<_>>(),
                "held {held:?}"
            );
            let warnings = host.warnings();
            assert_eq!(warnings.len(), 1, "held {held:?} warnings {warnings:?}");
            assert_eq!(warnings[0].0, WARN_PASTE_HELD_KEY_RESTORE_FAILED);
        }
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
    fn paste_stop_during_suspend_does_not_press_modifier() {
        // Abort lands inside the suspend release of a macro-held
        // Shift: the paste modifier must not still go down after
        // the stop (a fresh key-down, like KEYBOARD/MOUSE block),
        // and the suspended Shift stays released.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false).stop_on_send_key(
            161,
            KeyboardEventType::KeyUp,
            playback.stop_flag(),
        );
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        assert_eq!(host.entries(), vec!["key(161,KeyUp)".to_string()]);
        assert!(playback.held_injected_keys().is_empty());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn paste_stop_during_restore_suspended_presses_nothing_further() {
        // Abort lands while the first suspended key is being
        // re-pressed after the chord: the remaining suspended
        // keys must not still go down after the stop.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false).stop_on_send_key(
            164,
            KeyboardEventType::KeyDown,
            playback.stop_flag(),
        );
        playback.note_injected_key(164, KeyboardEventType::KeyDown);
        playback.note_injected_key(86, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let mut expected = vec!["key(86,KeyUp)".to_string(), "key(164,KeyUp)".to_string()];
        expected.extend(ctrl_v_keys());
        expected.push("key(164,KeyDown)".to_string());
        assert_eq!(host.entries(), expected);
        assert_eq!(playback.held_injected_keys(), vec![164]);
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn paste_restore_failure_after_stop_stays_silent_and_keeps_dedup() {
        // The re-press reports failure and the abort lands inside
        // that same call: no dialog for the aborted command, and
        // the one-time dedup slot survives for the next unstopped
        // failure, which still surfaces.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false)
            .fail_send_key_checked(161, KeyboardEventType::KeyDown)
            .stop_on_send_key(161, KeyboardEventType::KeyDown, playback.stop_flag());
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        playback.stopped.store(false, Ordering::Relaxed);
        *host.stop_on_send_key.lock().unwrap() = None;
        host.fail_send_key_checked
            .lock()
            .unwrap()
            .push((161, KeyboardEventType::KeyDown));
        playback.note_injected_key(161, KeyboardEventType::KeyDown);
        paste(&host, &mut playback);
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "paste-chord-held-key-restore-failed");
    }

    #[test]
    fn paste_panic_stop_during_drop_restore_presses_nothing_further() {
        // Same stop-during-restore on the unwind path: a backend
        // fault mid-chord restores suspended keys from Drop, but
        // an abort landing inside that restore must not still
        // press the remaining keys.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false).panic_on_v_down().stop_on_send_key(
            164,
            KeyboardEventType::KeyDown,
            playback.stop_flag(),
        );
        playback.note_injected_key(164, KeyboardEventType::KeyDown);
        playback.note_injected_key(86, KeyboardEventType::KeyDown);
        let r =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| paste(&host, &mut playback)));
        assert!(r.is_err());
        assert_eq!(
            host.entries(),
            vec![
                "key(86,KeyUp)".to_string(),
                "key(164,KeyUp)".to_string(),
                "keybd_event(162,KeyDown)".to_string(),
                "keybd_event(86,KeyDown)".to_string(),
                "keybd_event(86,KeyUp)".to_string(),
                "keybd_event(162,KeyUp)".to_string(),
                "key(164,KeyDown)".to_string(),
            ]
        );
    }

    #[test]
    fn type_text_stop_during_clear_skips_producer_and_restores() {
        // Abort lands inside the clear: the text producer (a date
        // format for TYPE DATE / compiled TYPE ENVIRONMENT, which
        // can fail) must not still run for the aborted command,
        // and the snapshot goes back with nothing pasted.
        let mut playback = MockPlayback::running();
        let host = MockHost::new(false)
            .with_text("keep")
            .stop_on_clear(playback.stop_flag());
        type_text_via_clipboard(
            || panic!("text producer must not run after stop"),
            &host,
            &mut playback,
        );
        assert_eq!(
            host.entries(),
            vec!["clear".to_string(), "set_text(keep)".to_string()]
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(playback.noted_keys.is_empty());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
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
        // argument: post-clear, pre-set — and a panic there restores the
        // snapshot before propagating (see the producer-panic test above).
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

        // Panic inside the producer: propagates, and the snapshot is
        // restored instead of leaving the clipboard cleared.
        let host2 = MockHost::new(false).with_text("keep");
        let mut playback2 = MockPlayback::running();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            type_text_via_clipboard(|| panic!("boom"), &host2, &mut playback2)
        }));
        assert!(r.is_err());
        assert_eq!(host2.text.lock().unwrap().clone(), "keep");
        assert!(
            host2.entries().iter().any(|e| e == "set_text(keep)"),
            "snapshot restored after mid-dance panic"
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
            // The most negative step itself: exact at zero, wraps
            // past the low end from -1.
            ("0", i32::MIN, "-2147483648"),
            ("-1", i32::MIN, "2147483647"),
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
    fn snapshot_text_at_cap_restores_past_cap_is_too_large() {
        // Exactly at the cap the text snapshot is retained and
        // restores; one byte past it nothing is retained, the
        // restore reports the loss instead of materializing the
        // oversize clipboard.
        let host = MockHost::new(false).with_text("12345");
        let snap = snapshot_all_capped(&host, 5);
        assert!(matches!(snap, ClipboardSnapshot::Text(Some(ref t)) if t == "12345"));
        *host.text.lock().unwrap() = "changed".to_string();
        assert!(restore(snap, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "12345");

        let snap = snapshot_all_capped(&host, 4);
        assert!(matches!(
            snap,
            ClipboardSnapshot::TooLarge {
                fallback_text: None
            }
        ));
        *host.text.lock().unwrap() = "changed".to_string();
        assert!(!restore(snap, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "changed");
    }

    #[test]
    fn type_text_oversize_clipboard_types_skips_restore_and_warns() {
        // A clipboard past the snapshot cap used to be copied
        // whole before the dance (OOM/hang risk mid-playback).
        // Now the typed text still pastes, the restore is
        // skipped, and the loss surfaces once naming the limit —
        // without carrying clipboard contents.
        let host = MockHost::new(false).with_text("huge-keep").text_too_large();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        let entries = host.entries();
        assert!(
            entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
            "paste chord must fire: {entries:?}"
        );
        assert_eq!(host.text.lock().unwrap().clone(), "typed");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-snapshot-too-large");
        assert!(warnings[0]
            .1
            .contains(&MAX_CLIPBOARD_SNAPSHOT_BYTES.to_string()));
        assert!(!warnings[0].1.contains("huge-keep"));
        assert!(!warnings[0].1.contains("typed"));
    }

    #[test]
    fn type_text_oversize_formats_restore_text_fallback_and_warn() {
        // Formats together past the cap (duplicated text formats,
        // a large image beside a caption) degrade to the in-cap
        // text channel instead of dropping the restore entirely;
        // the partial loss still warns once.
        let host = MockHost::new(true).with_text("keep").formats_too_large();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        let entries = host.entries();
        assert!(
            entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
            "paste chord must fire: {entries:?}"
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-snapshot-too-large");
    }

    #[test]
    fn type_text_oversize_snapshot_abort_before_clear_stays_quiet() {
        // Abort during the snapshot pause: the clipboard was
        // never disturbed, so the oversize snapshot must not
        // warn about a loss that did not happen.
        let host = MockHost::new(false).with_text("huge-keep").text_too_large();
        let mut playback = MockPlayback::running();
        let flag = playback.stop_flag();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Relaxed);
        });
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
        assert_eq!(host.text.lock().unwrap().clone(), "huge-keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_unreadable_snapshot_types_skips_restore_and_warns() {
        // The snapshot read produced no text (`Text(None)` — no
        // backend / read failure; an empty clipboard reads
        // `Some("")` on the shipped backends). The dance still
        // clears, writes and pastes, so the previous contents
        // are overwritten with nothing retained to put back:
        // that loss must surface once under its own key instead
        // of the restore silently no-opping — without carrying
        // clipboard contents.
        let host = MockHost::new(false).with_text("keep").snapshot_unreadable();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        let entries = host.entries();
        assert!(
            entries.iter().any(|e| e == "keybd_event(86,KeyDown)"),
            "paste chord must fire: {entries:?}"
        );
        assert_eq!(host.text.lock().unwrap().clone(), "typed");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-snapshot-unreadable");
        assert!(!warnings[0].1.contains("keep"));
        assert!(!warnings[0].1.contains("typed"));

        // Write never lands either: both losses queue, in that
        // order, like the write+restore-failure pair.
        let host = MockHost::new(false)
            .with_text("keep")
            .snapshot_unreadable()
            .contended();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert!(playback.noted_keys.is_empty());
        assert_eq!(host.text.lock().unwrap().clone(), "");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-write-failed".to_string(),
                "type-text-clipboard-snapshot-unreadable".to_string(),
            ]
        );
    }

    #[test]
    fn type_text_unreadable_snapshot_abort_before_clear_stays_quiet() {
        // Abort during the snapshot pause: the clipboard was
        // never disturbed, so the unreadable snapshot must not
        // warn about a loss that did not happen.
        let host = MockHost::new(false).with_text("keep").snapshot_unreadable();
        let mut playback = MockPlayback::running();
        let flag = playback.stop_flag();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Relaxed);
        });
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert!(host.entries().is_empty(), "entries {:?}", host.entries());
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_unreadable_snapshot_stop_after_clear_still_warns() {
        // Abort observed after the clear (the text evaluation is
        // where the stop lands): no write, no paste, and the
        // unreadable snapshot's restore is a no-op over the
        // cleared clipboard — the previous contents are gone
        // just the same, so the dedicated lost-restore warning
        // fires even though playback stopped, unlike the
        // abort-before-clear case above.
        let host = MockHost::new(false).with_text("keep").snapshot_unreadable();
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
        assert_eq!(warnings[0].0, "type-text-clipboard-snapshot-unreadable");
        assert!(!warnings[0].1.contains("keep"));
    }

    #[test]
    fn snapshot_unreadable_restore_reports_loss_empty_restores() {
        // `Text(None)` retained nothing, so its restore is a
        // no-op reporting the loss; an empty-but-readable
        // clipboard (`Some("")`) restores the empty state and
        // reports success — the two must not collapse.
        let host = MockHost::new(false).with_text("keep").snapshot_unreadable();
        let snap = snapshot_all(&host);
        assert!(matches!(snap, ClipboardSnapshot::Text(None)));
        *host.text.lock().unwrap() = "changed".to_string();
        assert!(!restore(snap, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "changed");

        let host = MockHost::new(false);
        let snap = snapshot_all(&host);
        assert!(matches!(snap, ClipboardSnapshot::Text(Some(ref t)) if t.is_empty()));
        *host.text.lock().unwrap() = "changed".to_string();
        assert!(restore(snap, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "");
    }

    #[test]
    fn type_text_partial_formats_snapshot_restores_text_and_warns() {
        // A partial all-formats snapshot must not restore a
        // subset silently: the text channel comes back as a
        // degraded restore and the possible loss of the other
        // formats surfaces once under its own key.
        let host = MockHost::new(true).with_text("keep").formats_partial();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-snapshot-incomplete");
        assert!(!warnings[0].1.contains("keep"));

        // Partial formats AND an unreadable text fallback:
        // nothing is retained, the typed text stays, and the
        // incomplete warning still fires (not silence, not the
        // empty-clipboard path).
        let host = MockHost::new(true)
            .with_text("keep")
            .formats_partial()
            .snapshot_unreadable();
        let snap = snapshot_all(&host);
        assert!(matches!(
            snap,
            ClipboardSnapshot::Incomplete {
                fallback_text: None
            }
        ));
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "typed");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec!["type-text-clipboard-snapshot-incomplete".to_string()]
        );
    }

    #[test]
    fn clipboard_format_non_text_content_classification() {
        for format in [
            "image/png",
            "IMAGE/JPEG",
            "text/html",
            // Parameterized spellings are ordinary MIME types
            // (the text/plain reader parses them as such): an
            // owner advertising only these still holds rich /
            // file content a text-only snapshot cannot retain.
            "text/html;charset=utf-8",
            "text/html; charset=UTF-8",
            "text/uri-list;charset=utf-8",
            "application/rtf;charset=utf-8",
            "text/uri-list",
            "x-special/gnome-copied-files",
            "PIXMAP",
        ] {
            assert!(clipboard_format_is_non_text_content(format), "{format}");
        }
        for format in [
            "UTF8_STRING",
            "text/plain;charset=utf-8",
            "text/plain",
            "STRING",
            "TARGETS",
            "chromium/x-source-url",
            // Essence matching stays exact: a look-alike type
            // is not the rich-text type.
            "text/htmlx;charset=utf-8",
            "application/x-qt-selection",
        ] {
            assert!(!clipboard_format_is_non_text_content(format), "{format}");
        }
    }

    #[test]
    fn type_text_non_text_clipboard_on_text_only_backend_warns() {
        // Backends without an all-formats snapshot (Linux/
        // macOS) retain only the text channel: an image-only
        // clipboard reads as empty text and a caption+image
        // copy as just the caption, so the dance used to
        // restore ""/the caption over the image with no sign
        // anything was lost. Positive non-text evidence must
        // degrade the snapshot to Incomplete: the text still
        // comes back, and the possible loss warns once.
        for (before, restored) in [("", ""), ("caption", "caption")] {
            let host = MockHost::new(false).with_text(before).non_text_content();
            let snap = snapshot_all(&host);
            assert!(
                matches!(
                    &snap,
                    ClipboardSnapshot::Incomplete { fallback_text }
                        if fallback_text.as_deref() == Some(before)
                ),
                "snapshot for {before:?} must be degraded, not clean text"
            );
            let mut playback = MockPlayback::running();
            type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
            assert_eq!(host.text.lock().unwrap().clone(), restored);
            let warnings = host.warnings();
            assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
            assert_eq!(warnings[0].0, "type-text-clipboard-snapshot-incomplete");
        }
        // Positively text-only stays the quiet clean restore.
        let host = MockHost::new(false).with_text("keep");
        assert!(matches!(
            snapshot_all(&host),
            ClipboardSnapshot::Text(Some(_))
        ));
    }

    #[test]
    fn type_text_restore_keeps_newer_clipboard_copy_and_warns() {
        // The dance holds the clipboard for 1000 ms after the
        // paste chord. A copy the user makes in that window
        // (modelled on the chord itself) is newer than the
        // snapshot: restoring over it would silently destroy
        // the deliberate copy to put back older contents.
        // The restore must be skipped, the newer copy kept,
        // and the un-restored snapshot surfaced once —
        // without carrying either contents. A copy landing
        // before the chord is adopted instead; see
        // `type_text_copy_between_clear_and_paste_is_adopted`.
        let host = MockHost::new(false)
            .with_text("keep")
            .copy_on_paste("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "type-text-clipboard-changed-during-type");
        assert!(!warnings[0].1.contains("keep"));
        assert!(!warnings[0].1.contains("new copy"));

        // A clean dance afterwards re-arms the warning, so a
        // later newer copy warns again instead of the loss
        // staying latched for the host's lifetime.
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        *host.copy_on_paste.lock().unwrap() = Some("newer copy".to_string());
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "newer copy");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-changed-during-type".to_string(),
                "type-text-clipboard-changed-during-type".to_string(),
            ]
        );

        // All-formats snapshot: the format restore is skipped
        // the same way, not just the text fallback.
        let host = MockHost::new(true)
            .with_text("keep")
            .copy_on_paste("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(
            !host.entries().iter().any(|e| e == "restore_formats"),
            "entries {:?}",
            host.entries()
        );
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec!["type-text-clipboard-changed-during-type".to_string()]
        );

        // Write never lands (contention gate) after the clear,
        // and the user copies during that window: the cleared
        // state is what the dance left, so the copy is newer
        // and the snapshot restore must not overwrite it
        // either. Both losses queue, like write+restore.
        let host = MockHost::new(false)
            .with_text("keep")
            .copy_after_clear("new copy")
            .contended();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-write-failed".to_string(),
                "type-text-clipboard-changed-during-type".to_string(),
            ]
        );

        // Degraded (partial) snapshot plus a newer copy: the
        // text fallback is not put back over the copy, and
        // both the incomplete snapshot and the skipped
        // restore surface — neither loss is silent.
        let host = MockHost::new(true)
            .with_text("keep")
            .formats_partial()
            .copy_on_paste("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-snapshot-incomplete".to_string(),
                "type-text-clipboard-changed-during-type".to_string(),
            ]
        );
    }

    #[test]
    fn type_text_copy_during_snapshot_pause_is_kept() {
        // A copy made during the 300 ms snapshot pause is
        // newer than the snapshot: the clear must not destroy
        // it only for the restore to put the older snapshot
        // back. The pre-clear re-check adopts a fresh snapshot
        // of the newer contents, so the dance restores those
        // and stays quiet — the user superseded the old
        // contents themselves. The copy lands 50 ms into the
        // pause, like the stop-during-pause tests.
        fn copy_during_pause(host: &Arc<MockHost>, text: &'static str) {
            let host = Arc::clone(host);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                *host.text.lock().unwrap() = text.to_string();
            });
        }

        // Text-only snapshot; the newer copy is longer than
        // the baseline, so the capped re-read proves the
        // change by overflow alone.
        let host = Arc::new(MockHost::new(false).with_text("keep"));
        copy_during_pause(&host, "new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // All-formats snapshot: the format snapshot is
        // re-taken over the newer copy, not restored stale.
        let host = Arc::new(MockHost::new(true).with_text("keep"));
        copy_during_pause(&host, "new");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new");
        assert_eq!(
            host.entries()
                .iter()
                .filter(|e| *e == "snapshot_formats")
                .count(),
            2,
            "entries {:?}",
            host.entries()
        );
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // Degraded (partial) snapshot plus a pause copy: the
        // re-snapshot's text fallback is the newer copy, so
        // that is what comes back; only the incomplete-format
        // loss warns, not a changed-clipboard loss.
        let host = Arc::new(MockHost::new(true).with_text("keep").formats_partial());
        copy_during_pause(&host, "new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec!["type-text-clipboard-snapshot-incomplete".to_string()]
        );

        // Unreadable at snapshot time, readable (with a newer
        // copy) by the pre-clear re-check: the re-snapshot
        // captures the current contents instead of warning
        // over a loss that has not happened yet.
        let host = Arc::new(MockHost::new(false).with_text("keep").snapshot_unreadable());
        {
            let host = Arc::clone(&host);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                *host.text.lock().unwrap() = "new copy".to_string();
                host.snapshot_unreadable.store(false, Ordering::Relaxed);
            });
        }
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_copy_between_clear_and_paste_is_adopted() {
        // A copy landing after the dance's clear but before
        // its write used to be overwritten by the write, the
        // counter re-baselined after the write swallowing it,
        // and the restore then put the older snapshot back —
        // the deliberate copy lost silently. The pre-write
        // guard now finds it still intact, adopts it as the
        // snapshot to restore, and the dance types and
        // restores the newer copy, quietly, like a copy made
        // during the snapshot pause.
        let paste_fired = |host: &MockHost| {
            host.entries()
                .iter()
                .any(|e| e == "keybd_event(86,KeyDown)")
        };

        // Immediately after the clear (text-only snapshot).
        let host = MockHost::new(false)
            .with_text("keep")
            .copy_after_clear("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(paste_fired(&host), "entries {:?}", host.entries());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // During the contention gate between clear and write.
        let host = MockHost::new(false)
            .with_text("keep")
            .copy_during_gate("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(paste_fired(&host), "entries {:?}", host.entries());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // Between write retries: the first attempt fails, the
        // copy lands in the retry pause, and the guard stops
        // the retry from overwriting it.
        let host = MockHost::new(false)
            .with_text("keep")
            .failing_try_sets(1)
            .copy_on_failed_try("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(paste_fired(&host), "entries {:?}", host.entries());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // The clear itself failed and the copy landed before
        // the write: the snapshot-time baseline is what the
        // guard compares against, and the copy is adopted
        // the same way.
        let host = MockHost::new(false)
            .with_text("keep")
            .copy_before_clear("new copy")
            .clear_fails();
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(paste_fired(&host), "entries {:?}", host.entries());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // A re-copy whose text matches the cleared state
        // (rich format over empty text) is invisible to the
        // text channel: only the counter sees it, and the
        // all-formats snapshot is re-taken over it. (Landing
        // before the counter re-baseline right after the
        // clear, it would be indistinguishable from the
        // clear's own counter move — the residual gap pinned
        // below.)
        let host = MockHost::new(true)
            .with_text("keep")
            .with_counter()
            .copy_during_gate("");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "");
        assert_eq!(
            host.entries()
                .iter()
                .filter(|e| *e == "snapshot_formats")
                .count(),
            2,
            "entries {:?}",
            host.entries()
        );
        assert!(paste_fired(&host), "entries {:?}", host.entries());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // Without a counter that same re-copy is undetectable
        // and the original snapshot restores over it — the
        // pre-counter behaviour, unchanged.
        let host = MockHost::new(true).with_text("keep").copy_after_clear("");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // Between the write and the paste chord: pasting
        // would put the user's newer copy into the target
        // instead of the typed text. The copy is adopted,
        // the typed text written again and pasted, and the
        // copy restored afterwards.
        let host = MockHost::new(false)
            .with_text("keep")
            .overwrite_once_after_write("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert_eq!(
            host.entries()
                .iter()
                .filter(|e| *e == "set_text(typed)")
                .count(),
            2,
            "entries {:?}",
            host.entries()
        );
        assert!(paste_fired(&host), "entries {:?}", host.entries());
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_clipboard_kept_changing_keeps_copy_and_pastes_nothing() {
        // A clipboard replaced after every write (a sync tool,
        // a password manager): adoption is bounded, so the
        // dance gives up instead of stalling or pasting the
        // newer contents into the target. The latest copy is
        // kept and both the skipped paste and the skipped
        // restore warn, without carrying any contents.
        let host = MockHost::new(false)
            .with_text("keep")
            .overwrite_after_write("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        assert!(
            !host
                .entries()
                .iter()
                .any(|e| e == "keybd_event(86,KeyDown)"),
            "entries {:?}",
            host.entries()
        );
        let warnings = host.warnings();
        let keys: Vec<String> = warnings.iter().map(|w| w.0.clone()).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-superseded".to_string(),
                "type-text-clipboard-changed-during-type".to_string(),
            ]
        );
        assert!(warnings
            .iter()
            .all(|w| !w.1.contains("keep") && !w.1.contains("new copy")));

        // A clean dance afterwards re-arms the superseded
        // warning, so a later kept-changing clipboard warns
        // again instead of staying latched.
        *host.concurrent_overwrite.lock().unwrap() = None;
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "new copy");
        *host.concurrent_overwrite.lock().unwrap() = Some("newer copy".to_string());
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "newer copy");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec![
                "type-text-clipboard-superseded".to_string(),
                "type-text-clipboard-changed-during-type".to_string(),
                "type-text-clipboard-superseded".to_string(),
                "type-text-clipboard-changed-during-type".to_string(),
            ]
        );
    }

    #[test]
    fn type_text_copy_in_recheck_to_clear_gap_is_residual_race() {
        // Pin the narrowed residual: a copy landing between
        // the pre-clear re-check's last read and the clear
        // itself is destroyed by the clear, and neither the
        // text channel nor the counter (re-baselined after
        // the dance's own clear, whose move is
        // indistinguishable from the copy's) can tell it from
        // the dance's own replacement afterwards. No
        // check-then-clear sequence without an atomic
        // clipboard compare-and-swap can close this gap; the
        // guard only shrinks it from the snapshot pause to
        // the reads themselves. The older snapshot restores
        // and no warning fires — if a backend ever gains an
        // atomic conditional clear, this pin should flip.
        let host = MockHost::new(false)
            .with_text("keep")
            .with_counter()
            .copy_before_clear("new copy");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn clipboard_changed_since_snapshot_needs_positive_evidence() {
        use ClipboardTextRead::*;
        let some = |t: &str| Text(Some(t.to_string()));
        assert!(clipboard_changed_since_snapshot(&some("a"), &some("b")));
        assert!(!clipboard_changed_since_snapshot(&some("a"), &some("a")));
        // Longer than the baseline cap, or now fitting where
        // the baseline did not: provably different.
        assert!(clipboard_changed_since_snapshot(&some("a"), &TooLarge));
        assert!(clipboard_changed_since_snapshot(&TooLarge, &some("a")));
        // No positive evidence: a failed read on either side,
        // or two oversize reads that could be the same huge
        // copy, keep the original snapshot.
        assert!(!clipboard_changed_since_snapshot(&Text(None), &some("a")));
        assert!(!clipboard_changed_since_snapshot(&some("a"), &Text(None)));
        assert!(!clipboard_changed_since_snapshot(&TooLarge, &TooLarge));
        assert!(!clipboard_changed_since_snapshot(&TooLarge, &Text(None)));
    }

    #[test]
    fn clipboard_counter_changed_needs_positive_evidence() {
        assert!(clipboard_counter_changed(Some(1), Some(2)));
        assert!(!clipboard_counter_changed(Some(1), Some(1)));
        // No counter on either side (unsupported backend, or a
        // failed read) is no evidence of a change, so the
        // text-only checks decide exactly as before.
        assert!(!clipboard_counter_changed(None, Some(2)));
        assert!(!clipboard_counter_changed(Some(1), None));
        assert!(!clipboard_counter_changed(None, None));
    }

    #[test]
    fn type_text_same_text_copy_during_snapshot_pause_is_resnapshotted() {
        // A re-copy during the snapshot pause whose plain text
        // is identical (rich text over the same text, one image
        // over another) is invisible to the text channel: only
        // the change counter tells it from the snapshotted
        // contents. With a counter the pre-clear re-check
        // adopts a fresh snapshot of the newer contents; the
        // copy lands 50 ms into the pause, like the text-change
        // pause test.
        fn copy_during_pause(host: &Arc<MockHost>, text: &'static str) {
            let host = Arc::clone(host);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                host.user_copy(text);
            });
        }
        let host = Arc::new(MockHost::new(true).with_text("keep").with_counter());
        copy_during_pause(&host, "keep");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(
            host.entries()
                .iter()
                .filter(|e| *e == "snapshot_formats")
                .count(),
            2,
            "entries {:?}",
            host.entries()
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // Without a counter the same copy is undetectable and
        // the original snapshot stands — the pre-counter
        // behaviour, unchanged.
        let host = Arc::new(MockHost::new(true).with_text("keep"));
        copy_during_pause(&host, "keep");
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(
            host.entries()
                .iter()
                .filter(|e| *e == "snapshot_formats")
                .count(),
            1,
            "entries {:?}",
            host.entries()
        );
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_same_text_copy_after_write_is_kept_and_warns() {
        // The dance's own clear/write/restore move the counter
        // too: a clean dance on a counter backend must restore
        // exactly as before, never reading its own replacements
        // as a newer copy.
        let host = Arc::new(MockHost::new(false).with_text("keep").with_counter());
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        // A re-copy of the typed text itself (rich format over
        // the same plain text) during the post-paste wait:
        // the text channel reads exactly what the dance left,
        // so only the counter sees it. The restore is skipped,
        // the newer copy kept, and the loss warns once under
        // the changed-clipboard key. The copy lands 900 ms in,
        // inside the 1000 ms post-paste wait.
        {
            let host = Arc::clone(&host);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                host.user_copy("typed");
            });
        }
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "typed");
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec!["type-text-clipboard-changed-during-type".to_string()]
        );

        // Without a counter the same copy is undetectable and
        // the snapshot restores over it — the pre-counter
        // behaviour, unchanged.
        let host = Arc::new(MockHost::new(false).with_text("keep"));
        {
            let host = Arc::clone(&host);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                host.user_copy("typed");
            });
        }
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &*host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "keep");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn restore_or_warn_counter_move_without_dance_write_keeps_copy() {
        // Neither the clear nor the write landed, so the dance
        // left nothing of its own: the counter baseline is the
        // snapshot-time value, and a move since — even with
        // the text unchanged — is a newer copy the restore
        // must not put the snapshot back over.
        let host = MockHost::new(false).with_text("keep").with_counter();
        let baseline = host.clipboard_change_counter();
        host.user_copy("keep");
        restore_or_warn(
            ClipboardSnapshot::Text(Some("keep".into())),
            &host,
            None,
            baseline,
        );
        assert!(
            !host.entries().iter().any(|e| e == "set_text(keep)"),
            "entries {:?}",
            host.entries()
        );
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(
            keys,
            vec!["type-text-clipboard-changed-during-type".to_string()]
        );

        // An unmoved counter restores as before.
        let host = MockHost::new(false).with_text("keep").with_counter();
        let baseline = host.clipboard_change_counter();
        restore_or_warn(
            ClipboardSnapshot::Text(Some("keep".into())),
            &host,
            None,
            baseline,
        );
        assert!(host.entries().iter().any(|e| e == "set_text(keep)"));
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn type_text_empty_clipboard_restores_quietly() {
        // Empty-but-readable (`Some("")`) is not an error: the
        // dance restores the empty state with no warning — the
        // error-vs-empty split must not turn it into a loss.
        let host = MockHost::new(false);
        let mut playback = MockPlayback::running();
        type_text_via_clipboard(|| "typed".to_string(), &host, &mut playback);
        assert_eq!(host.text.lock().unwrap().clone(), "");
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn increment_clipboard_oversize_read_is_not_integer() {
        // Only a counter is wanted: a clipboard past the numeric
        // cap (here a zero run long enough to parse uncapped)
        // is refused before allocation and takes the existing
        // not-integer path — no write, one warning.
        let huge = format!("{}41", "0".repeat(MAX_CLIPBOARD_NUMERIC_BYTES));
        let host = MockHost::new(false).with_text(&huge);
        assert!(!increment_clipboard(1, &host));
        assert_eq!(host.text.lock().unwrap().clone(), huge);
        assert_eq!(host.set_count(), 0);
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "increment-clipboard-not-integer");
    }

    #[test]
    fn increment_clipboard_read_failure_warns_as_read_failure() {
        // A failed read (`Text(None)` — clipboard locked or
        // unavailable, advertised text undecodable) is not a
        // non-integer clipboard: the contents were never seen,
        // so warning "does not contain an integer" sends the
        // user checking contents that may well be a counter.
        // Surface the read failure under its own key instead,
        // like IF CLIPBOARD does; still no write.
        let host = MockHost::new(false).with_text("41").snapshot_unreadable();
        assert!(!increment_clipboard(1, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "41");
        assert_eq!(host.set_count(), 0);
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 1, "warnings {warnings:?}");
        assert_eq!(warnings[0].0, "increment-clipboard-read-failed");
        assert!(
            warnings[0].1.contains("could not be read"),
            "warnings {warnings:?}"
        );

        // A landed read re-arms the warning: once the clipboard
        // reads (and increments) again, a later read failure is
        // new information and warns again instead of staying
        // latched for the host's lifetime.
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        assert!(increment_clipboard(1, &host));
        assert_eq!(host.text.lock().unwrap().clone(), "42");
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!increment_clipboard(1, &host));
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 2, "warnings {warnings:?}");
        assert_eq!(warnings[1].0, "increment-clipboard-read-failed");
    }

    #[test]
    fn increment_stop_mid_read_queues_no_warning() {
        // A stop landing while the clipboard read is in flight
        // must not still queue the not-an-integer warning for a
        // command the user just aborted — the write-failed
        // warning already stays silent after a stop, and SET /
        // CLEAR / TYPE TEXT do the same. The counter is still
        // left unchanged either way.
        let playback = MockPlayback::running();
        let host = MockHost::new(false)
            .with_text("abc")
            .stop_on_read(playback.stop_flag());
        assert!(!increment_clipboard_stoppable(1, &host, Some(&playback)));
        assert_eq!(host.text.lock().unwrap().clone(), "abc");
        assert_eq!(host.set_count(), 0);
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn clipboard_matches_bounded_reads_stay_exact_where_possible() {
        use ClipboardCompareType::*;
        // Empty/Equals decide from a bounded read with no
        // approximation and no warning: a long clipboard is
        // provably non-empty and unequal to a short compared
        // text, and CRLF clipboard text still equals its LF
        // compared form within twice the compared length.
        let host = MockHost::new(false).with_text(&"x".repeat(1000));
        assert!(!clipboard_matches(&host, "x", Empty));
        assert!(!clipboard_matches(&host, "x", Equals));
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());

        let host = MockHost::new(false).with_text("a\r\nb");
        assert!(clipboard_matches(&host, "a\nb", Equals));
        let host = MockHost::new(false).with_text("");
        assert!(clipboard_matches(&host, "x", Empty));

        // Contains/GreaterThan past the cap report false with a
        // one-time warning instead of reading without bound:
        // both compares queue the identical key+message, so the
        // gate surfaces it once, as the real hosts do.
        let host = MockHost::new(false).with_text("hello").text_too_large();
        assert!(!clipboard_matches(&host, "hell", Contains));
        assert!(!clipboard_matches(&host, "1", GreaterThan));
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(keys, vec!["if-clipboard-text-too-large".to_string()]);
    }

    #[test]
    fn clipboard_matches_failed_read_warns_instead_of_silent_empty() {
        use ClipboardCompareType::*;
        // A failed read (`Text(None)` — no clipboard backend, the
        // clipboard would not open, an advertised text format
        // could not be fetched) is not an empty clipboard: the
        // shipped backends read empty/non-text as `Some("")`.
        // Folding the failure into empty silently took the
        // EMPTY / NOT-EQUALS branch (or skipped the EQUALS one)
        // as if the contents had been checked. The branch
        // result is unchanged, but it must warn once per failure
        // stretch, like the oversize approximation, and re-arm
        // once a read lands again.
        let host = MockHost::new(false)
            .with_text("hello")
            .snapshot_unreadable();
        assert!(clipboard_matches(&host, "x", Empty));
        assert!(!clipboard_matches(&host, "hello", Equals));
        assert!(!clipboard_matches(&host, "hell", Contains));
        let keys: Vec<String> = host.warnings().into_iter().map(|w| w.0).collect();
        assert_eq!(keys, vec!["if-clipboard-read-failed".to_string()]);

        // A readable clipboard again (empty included) re-arms:
        // the next failed read is new information.
        host.snapshot_unreadable.store(false, Ordering::Relaxed);
        assert!(clipboard_matches(&host, "hello", Equals));
        host.snapshot_unreadable.store(true, Ordering::Relaxed);
        assert!(!clipboard_matches(&host, "hello", Equals));
        let warnings = host.warnings();
        assert_eq!(warnings.len(), 2, "warnings {warnings:?}");
        assert_eq!(warnings[1].0, "if-clipboard-read-failed");
        assert_ne!(warnings[0].1, warnings[1].1);

        // A genuinely empty clipboard stays silent.
        let host = MockHost::new(false).with_text("");
        assert!(clipboard_matches(&host, "x", Empty));
        assert!(host.warnings().is_empty(), "warnings {:?}", host.warnings());
    }

    #[test]
    fn clipboard_matches_decided_by_compared_text_never_reads_or_warns() {
        use ClipboardCompareType::*;
        // GreaterThan against a non-numeric / NaN / +Infinity
        // compared value is false for every clipboard: it must
        // not drain an oversize clipboard, nor warn that the
        // contents were too large to compare when nothing was
        // going to be compared.
        for compared in ["abc", "", "NaN", "Infinity", "1e999"] {
            let host = MockHost::new(false).with_text("999").text_too_large();
            assert!(
                !clipboard_matches(&host, compared, GreaterThan),
                "compared {compared:?}"
            );
            assert_eq!(
                host.reads.load(Ordering::Relaxed),
                0,
                "compared {compared:?} must not read the clipboard"
            );
            assert!(
                host.warnings().is_empty(),
                "compared {compared:?}: {:?}",
                host.warnings()
            );
        }
        // A numeric compared value still reads (and still warns
        // past the cap, as before).
        let host = MockHost::new(false).with_text("999").text_too_large();
        assert!(!clipboard_matches(&host, "1", GreaterThan));
        assert_eq!(host.reads.load(Ordering::Relaxed), 1);
        assert_eq!(host.warnings().len(), 1);

        // Contains with an empty needle is exactly "clipboard
        // is non-empty": an oversize clipboard proves it (the
        // old whole-text read reported false and warned), an
        // empty one does not, and neither warns.
        let host = MockHost::new(false).with_text("hello").text_too_large();
        assert!(clipboard_matches(&host, "", Contains));
        assert!(host.warnings().is_empty(), "{:?}", host.warnings());
        let host = MockHost::new(false).with_text("hello");
        assert!(clipboard_matches(&host, "", Contains));
        let host = MockHost::new(false).with_text("");
        assert!(!clipboard_matches(&host, "", Contains));
        assert!(host.warnings().is_empty(), "{:?}", host.warnings());

        // A needle of only collation-ignorable characters is
        // effectively empty under the culture-sensitive search,
        // so it decides the same way: any non-empty clipboard
        // contains it, however large, with no oversize warning.
        for needle in ["\u{00AD}", "\u{200B}\u{FEFF}"] {
            let host = MockHost::new(false).with_text("hello").text_too_large();
            assert!(
                clipboard_matches(&host, needle, Contains),
                "needle {needle:?}"
            );
            assert!(
                host.warnings().is_empty(),
                "needle {needle:?}: {:?}",
                host.warnings()
            );
            let host = MockHost::new(false).with_text("");
            assert!(
                !clipboard_matches(&host, needle, Contains),
                "needle {needle:?}"
            );
        }

        // Equals against an empty compared text is likewise
        // decided by the compared text alone: the non-Empty
        // compares require a non-empty clipboard, and a
        // non-empty clipboard never normalizes to "". A stored
        // empty Equals text (the edit dialog keeps one on an
        // untouched OK) must not still drain the clipboard —
        // or warn that it could not be read — for a constant
        // `false` (constant `true` under NOT).
        for host in [
            MockHost::new(false).with_text("hello").text_too_large(),
            MockHost::new(false)
                .with_text("hello")
                .snapshot_unreadable(),
            MockHost::new(false).with_text(""),
        ] {
            assert!(!clipboard_matches(&host, "", Equals));
            assert_eq!(
                host.reads.load(Ordering::Relaxed),
                0,
                "empty Equals must not read the clipboard"
            );
            assert!(host.warnings().is_empty(), "{:?}", host.warnings());
        }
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
