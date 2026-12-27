//! Bounded X11 clipboard text read for capped callers (editor
//! paste, copy read-back verify).
//!
//! The uncapped read goes through `arboard`, whose X11 reader has
//! no size bound: it requests the whole selection property in one
//! `GetProperty` (and, for an `INCR` transfer, reserves the
//! owner-declared lower-bound size up front), so a several-hundred
//! -MB clipboard is fully materialized in this process before a
//! caller-side cap can refuse it. This module is the direct
//! `x11rb` reader for the capped path only; snapshot/restore and
//! every other uncapped consumer keep the `arboard` path.
//!
//! How the bound holds, per transfer shape:
//! - Plain property: a one-unit `GetProperty` peek reports the
//!   property's total size (`value` + `bytes_after`) before any of
//!   it is drained, so an oversize selection is refused from its
//!   size alone. An in-cap selection is then drained in
//!   [`CHUNK_BYTES`] replies, never one cap-sized reply.
//! - `INCR`: the initial property carries the owner's lower-bound
//!   size; past the cap that alone refuses the read. Otherwise
//!   chunks are peeked and drained one at a time and the transfer
//!   is aborted (connection dropped, which destroys the requestor
//!   window — the `INCR` abort signal) as soon as the accumulated
//!   bytes pass the cap, so the owner is never asked for the rest.
//!
//! This module also owns the X11 clipboard change counter
//! ([`ClipboardChangeCounter`]) behind
//! `PlatformHost::clipboard_change_counter` on Linux: an XFixes
//! selection-owner event stream for `CLIPBOARD`, drained
//! synchronously on each poll, with clipboard-manager takeovers
//! of unchanged contents suppressed by manager identity and,
//! for managers that never claim `CLIPBOARD_MANAGER`, by the
//! takeover timing pattern plus a bounded text fingerprint
//! (see the counter's own docs for why
//! owner id / `TIMESTAMP` polling cannot do this).
//!
//! Format order and decoding mirror the `arboard` read this
//! replaces on the capped path: `UTF8_STRING`, the two
//! `text/plain;charset=…` spellings, `STRING` (ISO Latin-1, where
//! the cap is on the expanded UTF-8 length), `TEXT`, `text/plain`.
//! A refused format tries the next; every format refused (no
//! owner, or an owner offering no text) is empty-but-readable
//! `Some("")`. A transfer that actually fails — wrong-typed
//! reply, owner timeout/stall, connection error, invalid UTF-8
//! in an advertised text format — is a failed read
//! (`Text(None)`), NOT empty text, so a TYPE TEXT snapshot
//! warns about the possible loss instead of silently restoring
//! an empty clipboard over the previous contents. An oversize
//! selection whose bytes are also invalid UTF-8 reports
//! too-large, since the size is known before decoding.

use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, Property, Time, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::host::ClipboardTextRead;

/// Largest single `GetProperty` reply the drain asks for. The
/// paste cap is far larger than this; chunking keeps one reply
/// (and the transient buffer beside the accumulated text) small
/// even for an in-cap selection near the cap.
const CHUNK_BYTES: usize = 64 * 1024;
/// How long to wait for the owner's `SelectionNotify` per format
/// (the same budget the uncapped reader allows: producing a
/// conversion can take seconds for some owners).
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(4);
/// Overall budget for an `INCR` transfer once it starts. Chunks
/// move over the local X socket, so this only trips on an owner
/// that stalls or trickles; without it a slow-drip owner could
/// hold the caller (paste runs on the UI thread) indefinitely.
const INCR_TIMEOUT: Duration = Duration::from_secs(10);

/// Text formats in the order the uncapped reader tries them, with
/// whether the payload is ISO Latin-1 (`STRING`) rather than
/// UTF-8.
const TEXT_FORMATS: [(&str, bool); 6] = [
    ("UTF8_STRING", false),
    ("text/plain;charset=utf-8", false),
    ("text/plain;charset=UTF-8", false),
    ("STRING", true),
    ("TEXT", false),
    ("text/plain", false),
];

/// Read the `CLIPBOARD` selection as text, refusing anything past
/// `max_bytes` of UTF-8 without materializing it.
///
/// `Err` is only for "no X11 clipboard backend at all" (connect
/// or setup failure) — the caller maps it to the same
/// unavailable-clipboard warning + `Text(None)` the uncapped path
/// produces. No owner / every text format refused is
/// empty-but-readable `Text(Some(""))`; an in-transfer failure
/// (timeout, wrong type, invalid UTF-8, connection error) is
/// `Text(None)` — a failed read, not an empty clipboard.
pub(crate) fn clipboard_get_text_capped(max_bytes: usize) -> Result<ClipboardTextRead, String> {
    let reader = Reader::new()?;
    Ok(reader.read_capped(max_bytes))
}

/// Whether the `CLIPBOARD` owner offers non-text content
/// (image/rich/file targets) a text-only snapshot cannot
/// retain, from its `TARGETS` list. No owner is positively
/// empty (`Some(false)`); a refused/slow/malformed `TARGETS`
/// answer, or no X11 backend at all, is no evidence (`None`)
/// — the snapshot then keeps its quiet text fallback instead
/// of warning on a guess.
pub(crate) fn clipboard_has_non_text_content() -> Option<bool> {
    Reader::new().ok()?.has_non_text_content()
}

struct Reader {
    conn: RustConnection,
    win: u32,
    clipboard: u32,
    targets: u32,
    incr: u32,
    property: u32,
    formats: Vec<(u32, bool)>,
}

/// Outcome of asking the owner for one format.
enum FormatOutcome {
    Text(String),
    TooLarge,
    /// Owner refused this format; try the next.
    Refused,
    /// Owner did not answer for this format in time; try the
    /// next, but remember the read may have failed rather than
    /// found an empty/non-text clipboard.
    TimedOut,
    /// Transfer failed; the whole read is a failed read
    /// (`Text(None)`), not empty text.
    Failed,
}

/// Outcome of asking the owner for one conversion target.
enum Conversion {
    /// The property holds the converted value (or an `INCR`
    /// announcement of it).
    Ready,
    Refused,
    TimedOut,
    Failed,
}

/// Outcome of draining one property value.
enum PropertyOutcome {
    /// Complete value, at most the caller's limit.
    Value(Vec<u8>),
    TooLarge,
    /// Property type is not what was asked for (the initial
    /// selection reply uses this to spot `INCR`).
    WrongType {
        type_: u32,
        /// First bytes of the value (the `INCR` lower bound).
        head: Vec<u8>,
    },
    Failed,
}

/// Fold per-format outcomes into the read result, pulling
/// lazily so a decisive outcome (text, too-large, failed
/// transfer) stops asking the owner for further formats.
/// Every format refused = empty/non-text clipboard
/// (`Some("")`); a failed transfer, or timeouts with no
/// success, = failed read (`None`) — the error-vs-empty split
/// the snapshot warning depends on. Pure, for unit tests.
fn resolve_format_outcomes(outcomes: impl Iterator<Item = FormatOutcome>) -> ClipboardTextRead {
    let mut timed_out = false;
    for outcome in outcomes {
        match outcome {
            FormatOutcome::Text(text) => {
                return ClipboardTextRead::Text(Some(text));
            }
            FormatOutcome::TooLarge => return ClipboardTextRead::TooLarge,
            FormatOutcome::Refused => continue,
            FormatOutcome::TimedOut => timed_out = true,
            // A failed transfer is a failed read: nothing was
            // retained, and reporting empty text would let a
            // snapshot restore "" over real contents without
            // the loss warning.
            FormatOutcome::Failed => return ClipboardTextRead::Text(None),
        }
    }
    if timed_out {
        // An owner that never answered is not proof of an
        // empty/non-text clipboard (that owner refuses
        // promptly, as does the server when there is none).
        ClipboardTextRead::Text(None)
    } else {
        ClipboardTextRead::Text(Some(String::new()))
    }
}

impl Reader {
    fn new() -> Result<Self, String> {
        let (conn, screen_num) =
            x11rb::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| "X11 server reported no screen".to_owned())?
            .root;
        let win = conn
            .generate_id()
            .map_err(|e| format!("X11 window id allocation failed: {e}"))?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            // PropertyChange is how INCR chunks announce
            // themselves on this window.
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| format!("X11 window creation failed: {e}"))?;
        let intern = |name: &str| -> Result<u32, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| format!("X11 atom intern failed: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("X11 atom intern failed: {e}"))
        };
        let clipboard = intern("CLIPBOARD")?;
        let targets = intern("TARGETS")?;
        let incr = intern("INCR")?;
        let property = intern("OPENRECORDER_CLIPBOARD")?;
        let mut formats = Vec::with_capacity(TEXT_FORMATS.len());
        for (name, latin1) in TEXT_FORMATS {
            formats.push((intern(name)?, latin1));
        }
        conn.flush().map_err(|e| format!("X11 flush failed: {e}"))?;
        Ok(Self {
            conn,
            win,
            clipboard,
            targets,
            incr,
            property,
            formats,
        })
    }

    fn read_capped(&self, max_bytes: usize) -> ClipboardTextRead {
        resolve_format_outcomes(
            self.formats
                .iter()
                .map(|&(format, latin1)| self.read_format(format, latin1, max_bytes)),
        )
    }

    fn read_format(&self, format: u32, latin1: bool, max_bytes: usize) -> FormatOutcome {
        match self.request_conversion(format, NOTIFY_TIMEOUT) {
            Conversion::Ready => self.read_selection_value(format, latin1, max_bytes),
            Conversion::Refused => FormatOutcome::Refused,
            // No answer for this format; move on to the next
            // format, but flag it: if none answers, this was
            // a stalled owner, not an empty clipboard.
            Conversion::TimedOut => FormatOutcome::TimedOut,
            Conversion::Failed => FormatOutcome::Failed,
        }
    }

    /// Ask the owner to convert the selection to `target` onto
    /// the requestor property and wait for its answer.
    fn request_conversion(&self, target: u32, timeout: Duration) -> Conversion {
        // Clear any stale value so the owner's write is the one
        // observed, then ask for the conversion.
        let _ = self.conn.delete_property(self.win, self.property);
        if self
            .conn
            .convert_selection(
                self.win,
                self.clipboard,
                target,
                self.property,
                Time::CURRENT_TIME,
            )
            .is_err()
            || self.conn.flush().is_err()
        {
            return Conversion::Failed;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() >= deadline {
                return Conversion::TimedOut;
            }
            let event = match self.conn.poll_for_event() {
                Ok(Some(event)) => event,
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(_) => return Conversion::Failed,
            };
            let Event::SelectionNotify(event) = event else {
                continue;
            };
            if event.requestor != self.win || event.selection != self.clipboard {
                continue;
            }
            if event.property == u32::from(AtomEnum::NONE) || event.target != target {
                return Conversion::Refused;
            }
            return Conversion::Ready;
        }
    }

    /// [`clipboard_has_non_text_content`] on this connection:
    /// the owner's `TARGETS` names decide. At most 256 targets
    /// are read; an oversize/`INCR`/wrong-typed list is no
    /// evidence, like a refused or slow answer.
    fn has_non_text_content(&self) -> Option<bool> {
        let owner = self
            .conn
            .get_selection_owner(self.clipboard)
            .ok()?
            .reply()
            .ok()?
            .owner;
        if owner == u32::from(AtomEnum::NONE) {
            return Some(false);
        }
        match self.request_conversion(self.targets, Duration::from_secs(1)) {
            Conversion::Ready => {}
            Conversion::Refused | Conversion::TimedOut | Conversion::Failed => return None,
        }
        let atom_type = u32::from(AtomEnum::ATOM);
        let bytes = match self.read_property(atom_type, 256 * 4) {
            PropertyOutcome::Value(bytes) => bytes,
            PropertyOutcome::TooLarge
            | PropertyOutcome::WrongType { .. }
            | PropertyOutcome::Failed => return None,
        };
        let _ = self.conn.delete_property(self.win, self.property);
        let _ = self.conn.flush();
        if bytes.len() % 4 != 0 {
            return None;
        }
        let mut unknown_name = false;
        for chunk in bytes.chunks_exact(4) {
            let atom = u32::from_ne_bytes(chunk.try_into().expect("4-byte chunk"));
            match self
                .conn
                .get_atom_name(atom)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(reply) => {
                    let name = String::from_utf8_lossy(&reply.name);
                    if crate::clipboard::clipboard_format_is_non_text_content(&name) {
                        return Some(true);
                    }
                }
                // A target whose name cannot be read might be
                // the image: no clean verdict either way.
                None => unknown_name = true,
            }
        }
        if unknown_name {
            None
        } else {
            Some(false)
        }
    }

    /// The owner answered: the property holds either the whole
    /// value or an `INCR` announcement.
    fn read_selection_value(&self, format: u32, latin1: bool, max_bytes: usize) -> FormatOutcome {
        match self.read_property(format, max_bytes) {
            PropertyOutcome::Value(bytes) => {
                let _ = self.conn.delete_property(self.win, self.property);
                let _ = self.conn.flush();
                decode_capped(bytes, latin1, max_bytes)
            }
            PropertyOutcome::TooLarge => {
                // Plain property: the owner is done, deleting
                // frees the oversize value on the server now
                // instead of at disconnect.
                let _ = self.conn.delete_property(self.win, self.property);
                let _ = self.conn.flush();
                FormatOutcome::TooLarge
            }
            PropertyOutcome::WrongType { type_, head } if type_ == self.incr => {
                self.read_incr(format, latin1, max_bytes, &head)
            }
            PropertyOutcome::WrongType { .. } | PropertyOutcome::Failed => FormatOutcome::Failed,
        }
    }

    /// `INCR` transfer: `head` is the owner's lower-bound size.
    /// Each chunk is acknowledged by deleting the property; an
    /// empty chunk ends the transfer. Aborting is dropping the
    /// connection (the requestor window is destroyed), so on
    /// `TooLarge`/`Failed` the property is deliberately NOT
    /// deleted — deleting would ask the owner for the next chunk
    /// of a transfer being refused.
    fn read_incr(&self, format: u32, latin1: bool, max_bytes: usize, head: &[u8]) -> FormatOutcome {
        if incr_lower_bound(head).is_some_and(|bound| bound as usize > max_bytes) {
            return FormatOutcome::TooLarge;
        }
        // Deleting the announcement starts the chunk flow.
        if self.conn.delete_property(self.win, self.property).is_err() || self.conn.flush().is_err()
        {
            return FormatOutcome::Failed;
        }
        let deadline = Instant::now() + INCR_TIMEOUT;
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            if Instant::now() >= deadline {
                return FormatOutcome::Failed;
            }
            let event = match self.conn.poll_for_event() {
                Ok(Some(event)) => event,
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(_) => return FormatOutcome::Failed,
            };
            let Event::PropertyNotify(event) = event else {
                continue;
            };
            if event.window != self.win
                || event.atom != self.property
                || event.state != Property::NEW_VALUE
            {
                continue;
            }
            let limit = max_bytes.saturating_sub(bytes.len());
            match self.read_property(format, limit) {
                PropertyOutcome::Value(chunk) => {
                    let done = chunk.is_empty();
                    bytes.extend_from_slice(&chunk);
                    // Acknowledge: deleting asks for the next
                    // chunk (or tidies up after the terminator).
                    if self.conn.delete_property(self.win, self.property).is_err()
                        || self.conn.flush().is_err()
                    {
                        return FormatOutcome::Failed;
                    }
                    if done {
                        return decode_capped(bytes, latin1, max_bytes);
                    }
                }
                PropertyOutcome::TooLarge => return FormatOutcome::TooLarge,
                PropertyOutcome::WrongType { .. } | PropertyOutcome::Failed => {
                    return FormatOutcome::Failed;
                }
            }
        }
    }

    /// Drain the property value, accepting at most `limit` bytes.
    /// A one-unit peek learns the total size first, so an
    /// oversize value is refused without draining it; the drain
    /// itself re-checks every chunk, so a value that grows
    /// between peek and drain (a misbehaving owner rewriting the
    /// property) still cannot pass the limit.
    fn read_property(&self, expected_type: u32, limit: usize) -> PropertyOutcome {
        let peek = match self
            .conn
            .get_property(false, self.win, self.property, AtomEnum::ANY, 0, 1)
        {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply,
                Err(_) => return PropertyOutcome::Failed,
            },
            Err(_) => return PropertyOutcome::Failed,
        };
        if peek.type_ == u32::from(AtomEnum::NONE) {
            return PropertyOutcome::Failed;
        }
        if peek.type_ != expected_type {
            return PropertyOutcome::WrongType {
                type_: peek.type_,
                head: peek.value,
            };
        }
        let total = peek.value.len().saturating_add(peek.bytes_after as usize);
        if total > limit {
            return PropertyOutcome::TooLarge;
        }
        let mut bytes: Vec<u8> = Vec::with_capacity(total);
        let mut offset_units: u32 = 0;
        loop {
            // Ask for at most one chunk, and never more than the
            // limit plus one byte (the extra byte is how growth
            // past the peeked total is detected). `long_length`
            // counts 4-byte units.
            let want = CHUNK_BYTES.min(limit.saturating_sub(bytes.len()).saturating_add(1));
            let want_units = (want.div_ceil(4).max(1)) as u32;
            let reply = match self.conn.get_property(
                false,
                self.win,
                self.property,
                expected_type,
                offset_units,
                want_units,
            ) {
                Ok(cookie) => match cookie.reply() {
                    Ok(reply) => reply,
                    Err(_) => return PropertyOutcome::Failed,
                },
                Err(_) => return PropertyOutcome::Failed,
            };
            if reply.type_ != expected_type {
                return PropertyOutcome::Failed;
            }
            if reply.value.is_empty() && reply.bytes_after > 0 {
                // No progress is possible; do not spin.
                return PropertyOutcome::Failed;
            }
            bytes.extend_from_slice(&reply.value);
            if bytes.len() > limit {
                return PropertyOutcome::TooLarge;
            }
            if reply.bytes_after == 0 {
                return PropertyOutcome::Value(bytes);
            }
            // More remains, so this reply filled the requested
            // units; advance past exactly what arrived. A reply
            // that is not a whole number of units with more
            // behind it cannot be offset past precisely.
            if reply.value.len() % 4 != 0 {
                return PropertyOutcome::Failed;
            }
            offset_units = match offset_units.checked_add((reply.value.len() / 4) as u32) {
                Some(next) => next,
                None => return PropertyOutcome::Failed,
            };
        }
    }
}

/// The `INCR` announcement value: one CARD32 lower bound on the
/// total size, when the owner sent a well-formed one.
fn incr_lower_bound(head: &[u8]) -> Option<u32> {
    let bytes: [u8; 4] = head.get(..4)?.try_into().ok()?;
    Some(u32::from_ne_bytes(bytes))
}

/// Decode a drained value under the cap. Raw bytes are already
/// bounded by `max_bytes`; `STRING` Latin-1 can still expand
/// past it (each byte above ASCII becomes two UTF-8 bytes), so
/// the expanded length is checked before the `String` is built.
/// Invalid UTF-8 in an advertised text format is a failed read
/// (`Failed` -> `Text(None)`), not empty text: contents exist
/// that a snapshot could not retain.
fn decode_capped(bytes: Vec<u8>, latin1: bool, max_bytes: usize) -> FormatOutcome {
    if latin1 {
        if latin1_utf8_len(&bytes) > max_bytes {
            return FormatOutcome::TooLarge;
        }
        FormatOutcome::Text(bytes.into_iter().map(|b| b as char).collect())
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => FormatOutcome::Text(text),
            Err(_) => FormatOutcome::Failed,
        }
    }
}

/// UTF-8 byte length of Latin-1 `bytes` decoded byte-per-char.
fn latin1_utf8_len(bytes: &[u8]) -> usize {
    bytes.iter().map(|b| if *b < 0x80 { 1 } else { 2 }).sum()
}

/// Clipboard change counter for X11 sessions, behind
/// `PlatformHost::clipboard_change_counter`: a count of
/// `CLIPBOARD` ownership assertions that are not a clipboard
/// manager preserving the current contents, fed by XFixes
/// selection-owner notifications drained synchronously on each
/// poll. Only equality is meaningful (see the trait docs).
///
/// Why an event stream, and not a polled fingerprint:
///
/// - The selection-owner window id misses a same-owner re-copy
///   (the common same-text case: copying the same text again
///   in the same app) and moves when a clipboard manager
///   seizes ownership of unchanged contents, which would read
///   as a newer copy and block the TYPE TEXT dance's paste /
///   restore for no reason.
/// - The ICCCM `TIMESTAMP` target (when the selection was
///   acquired) has both problems in mirror image: support is
///   optional in practice — `arboard`, which owns the
///   selection after this process's own clear/write, does not
///   serve it at all, so the dance's post-write re-baseline
///   would read `None` and disable every later check — and a
///   manager takeover acquires the selection at a new time,
///   so it moves exactly like a genuine copy. Owner +
///   timestamp combined still cannot tell a takeover from a
///   copy, because in the final state they are identical:
///   same contents, new owner, new acquisition time.
/// - XFixes `SelectSelectionInput` reports every ownership
///   assertion as it happens, including a same-owner re-copy
///   (verified under Xvfb: re-asserting ownership from the
///   same window fires `SetSelectionOwner`), and the event
///   order is what separates the two cases a fingerprint
///   cannot: a genuine copy followed by a manager takeover is
///   two assertions, a takeover preserving the contents is
///   one, by the manager. So the counter also watches the
///   `CLIPBOARD_MANAGER` selection and suppresses a `CLIPBOARD`
///   assertion by the manager — the same window that owns
///   `CLIPBOARD_MANAGER`, or any window of the same process
///   (XRes local-client pid: managers commonly claim
///   `CLIPBOARD_MANAGER` from one window and serve `CLIPBOARD`
///   from a toolkit clipboard window of the same process).
///
/// A manager that never claims `CLIPBOARD_MANAGER`
/// (selection-sync and persistence daemons) or claims it
/// only after taking over is separated by timing instead,
/// from the XFixes event timestamps (server milliseconds,
/// so the pattern is visible even when the queue is drained
/// long after the fact). A preserving takeover is an
/// assertion by a different owner within
/// [`TAKEOVER_GRACE_MS`] of the event that triggered it:
/// the previous owner dying (the daemon already holds the
/// contents and only has to assert), or the counted
/// assertion whose contents it read and re-owns — including
/// this process's own clear/write during the TYPE TEXT
/// dance, which is exactly where a counted takeover would
/// otherwise read as the user copying over the dance. Such
/// an assertion is suppressed, with three exemptions that
/// keep genuine copies counted: the same owner window
/// re-asserting (the same-text re-copy this counter exists
/// to see), another window of the same process as the
/// counted assertion, and this process itself. A process
/// suppressed this way [`PRESERVER_STRIKES`] times is
/// learned as a preserver and suppressed thereafter even
/// outside the grace window (its slow or periodic
/// re-assertions); and a `CLIPBOARD_MANAGER` claim by the
/// process whose assertion is the only counted one since
/// the count was last exposed un-counts that assertion —
/// the slow-claim takeover, recognised before any baseline
/// could include it.
///
/// A bounded text fingerprint narrows both timing errors
/// where it can be attributed soundly. At a poll where the
/// last counted assertion is still the current owner, the
/// watcher hashes the text it serves (decoded, capped,
/// short deadline; the text itself is never stored). A
/// later assertion by a different owner is read the same
/// way only while it is still the current owner and is the
/// last `CLIPBOARD` assertion in the drain, so the text
/// read is the text that assertion serves — never whatever
/// a later assertion replaced it with, which is why a
/// plain drain-time contents comparison was rejected. The
/// verdict is deliberately asymmetric. Different non-empty
/// text inside the grace window is not a preserve of the
/// anchored contents (a preserver serves the text it took
/// over; serving other text means the contents changed,
/// including a stale daemon rolling the clipboard back),
/// so it counts like any copy and earns no preserver
/// strike. Identical non-empty text asserted after the
/// anchored owner died counts as a preserve however slow
/// it was, provided the fingerprint is fresh
/// ([`FINGERPRINT_FRESH`]): the contents would otherwise
/// be gone, and restoring the snapshot over text-identical
/// contents loses no text. Identical text also suppresses
/// a slow immediate takeover while the anchored owner is
/// still alive when the asserting process already carries
/// a preserver strike — it has previously asserted in
/// takeover pattern (inside the grace window after a
/// counted assertion or a death, text not differing), so
/// pattern history plus identical text is two independent
/// signals, where either alone is ambiguous: identical
/// text alone is the genuine same-text re-copy, and one
/// strike alone never suppresses (learning takes
/// [`PRESERVER_STRIKES`] for text-blind suppression). No
/// freshness bound applies there: the anchor is still the
/// last counted assertion, so the identical text is still
/// the current contents, however old the capture.
///
/// One acquisition-time subset separates the remaining
/// slow shape — identical text, anchored owner still
/// alive, asserting process with no strike yet — when the
/// anchored owner served the ICCCM `TIMESTAMP` target.
/// That value is when its owner acquired the selection,
/// and it is fingerprinted beside the text. A candidate
/// serving identical text and reporting the anchor's
/// exact acquisition millisecond for a strictly later
/// assertion preserved the original acquisition time: a
/// genuine copy acquires at its own copy moment, after
/// the anchored assertion, and reports that moment, so
/// the anchor's exact value is not a shape it produces.
/// Such an assertion is suppressed and earns a preserver
/// strike, like the strike-plus-text shape. Every other
/// `TIMESTAMP` outcome is no evidence either way and
/// leaves the assertion counted exactly as before: the
/// anchor or the candidate refusing the target (support
/// is a toolkit trait — a GTK/Qt owner serves it, an
/// `arboard` owner does not), a zero value, and a
/// differing value, which is what a preserver asserting
/// with a fresh takeover time reports, indistinguishably
/// from a copy. No freshness bound applies, for the same
/// reason as the strike shape: the anchor is still the
/// last counted assertion.
///
/// A second acquisition-time subset needs no `TIMESTAMP`
/// from the anchor at all. A preserver reacting to the
/// anchored assertion commonly reports that event's own
/// timestamp as its acquisition time — toolkits stamp a
/// selection assertion made while handling an event with
/// the event's time — even when fetching the contents
/// delays its assertion well past the grace window. So a
/// candidate serving identical text, asserting more than
/// the grace window after the anchored assertion while
/// that owner is still alive, and reporting the anchored
/// assertion's exact event millisecond as its `TIMESTAMP`
/// is suppressed and earns a strike, like the
/// preserved-acquisition shape. Exactness is the whole
/// signal: a neighbouring value is no evidence (a genuine
/// copy triggered a millisecond either side of the anchor
/// and asserted late is the same shape as a preserver
/// stamping its fetch start), a fresh value at the
/// assertion is the copy shape verbatim, and an old,
/// future or bogus value is a broken `TIMESTAMP` owner,
/// not a preserve. The accepted mirror is narrow: a
/// genuine copy whose triggering event landed in the
/// anchor's exact millisecond and whose assertion was
/// then delayed past the grace window. The death event's
/// exact millisecond is not used this way past the fresh
/// fingerprint bound: identical text after the death is
/// already suppressed while the fingerprint is fresh,
/// and past that bound a daemon restoring long-dead
/// contents must count however it stamps the assertion.
///
/// A manager takeover also earns its process a preserver
/// strike, although the manager rule already suppresses
/// it: the identity is positively resolved, so when the
/// manager later releases `CLIPBOARD_MANAGER` (replaced,
/// or its manager window dies while the process lives on
/// preserving) the strike plus identical text suppresses
/// its slow re-assertion exactly as for a non-claiming
/// daemon, where before it counted as a fresh copy.
/// Differing text from that process still counts below
/// the learned threshold, and a same-text history pick
/// from it is the manager residual already accepted
/// while it held the manager selection.
///
/// One rich-format subset is compared, in the counting
/// direction only, on the same logic as differing text:
/// the served contents demonstrably differ from the
/// anchored ones. When the anchored owner offered
/// `text/html`, its bytes are fingerprinted beside the
/// text; a candidate offering `text/html` whose bytes
/// differ is not serving the anchored contents verbatim
/// (a preserver serves what it fetched, or a subset of
/// it), so it counts in the grace window, after the
/// death, and from a strike-carrying process alike —
/// restoring the snapshot over it would clobber rich
/// contents the snapshot never held. Likewise a candidate
/// offering an `image/*` format the anchored owner never
/// offered: an image cannot be synthesised from the
/// anchored text, so the contents gained a format the
/// anchor did not have, however it got there. Everything
/// else about targets is not evidence either way. A
/// preserver commonly serves a subset of the original
/// formats, so missing formats prove nothing — a genuine
/// plain-text copy from a terminal or editor is the same
/// subset shape. Text-spelling variants are routinely
/// synthesised from one fetched format, and `text/html` /
/// `text/uri-list` can be synthesised from plain text (a
/// URL especially), so a candidate merely *adding* those
/// proves nothing either; only differing bytes of a
/// format the anchor itself offered, or an added image,
/// count. Any unreadable, oversize, stale or
/// unattributable fingerprint falls back to the timing
/// rules alone.
///
/// Draining synchronously on poll, rather than from a watcher
/// thread, keeps the dance's own clear/write ordered: the
/// helper reports `ready` only after taking ownership, by
/// which time the server has already queued the assertion
/// event on this connection, so the re-baseline poll that
/// follows the write always includes it instead of racing a
/// thread and then reading the dance's own write as a newer
/// copy. Events queued while the host is idle are folded in
/// at the next poll; once one genuine assertion has moved the
/// count in a drain, later assertions in the same drain need
/// no pid classification (the count already differs from any
/// earlier baseline, and the next baseline is taken after the
/// drain), so a long idle queue costs no round-trips.
///
/// Residuals, all false-negative or narrowly scoped rather
/// than the old blanket `None`: a non-claiming preserver
/// that reacts slower than the grace window and has not yet
/// been learned still reads as a copy when the fingerprint
/// cannot vouch for it — no fresh fingerprint (the anchored
/// owner was never polled while alive, its text was empty,
/// oversize or unreadable, or the candidate had already
/// been superseded at drain time), a preserve of non-text
/// contents, or a slow immediate takeover while the copied
/// owner is still alive by a process with no preserver
/// strike yet whose `TIMESTAMP` does not prove it
/// preserved the anchor's acquisition time (the anchor
/// served none, the candidate refuses it, or it asserted
/// with a fresh time), where identical text is in
/// principle indistinguishable from the genuine same-text
/// re-copy this counter exists to see — same observable
/// shape (different process, identical text, no death,
/// outside the grace window), and no other observable
/// separates them either — so it counts, as does a slow
/// claim recognised only after the count was
/// exposed with the takeover already in a baseline
/// (un-counting then would itself move the count against
/// that baseline); conversely a genuine copy by a different
/// owner within the grace window whose text is identical
/// to the anchored contents (or unreadable) is suppressed
/// like a takeover, which requires a sub-grace copy the
/// user cannot make by hand after the dance's own write,
/// though a script can, a genuine re-copy of identical
/// text after the previous owner died, whose rich
/// formats are a subset of or byte-identical to the
/// anchored ones, is suppressed like the preserve it
/// resembles (restoring over it loses no text), and a
/// genuine identical-text copy by a process carrying a preserver
/// strike is suppressed like the slow takeover it
/// resembles — in each case the observable shape (pid,
/// timing, identical text, targets) is one a preserve
/// produces verbatim, so counting it would count the
/// preserve too; a genuine copy made from the manager or
/// learned-preserver process itself (picking a history
/// entry) is suppressed
/// like its takeovers, likewise leaving differing text to
/// the text channel. The remaining X11 observables were
/// audited for a separating subset; the sound subsets
/// are the two `TIMESTAMP` values above. Beyond them,
/// `TIMESTAMP` reports when its owner acquired the
/// selection, which for a takeover asserting with a fresh
/// time is the takeover and for a copy is the copy — the
/// assertion time either way, with support itself a
/// toolkit trait both classes show (a GTK/Qt daemon
/// serves it, an `arboard` app does not) — so a differing
/// or absent value separates nothing. The full `TARGETS`
/// list and its order separate nothing either: a
/// preserver serves the fetched formats or a subset in
/// fetched relative order, and a genuine copy from the
/// same toolkit serves the same list in the same order —
/// for text-only contents the two lists are commonly
/// identical verbatim, order included — while an order
/// difference is a toolkit trait a daemon on another
/// toolkit shows just as a genuine copy does. The gap
/// between an XFixes event's server timestamp and the
/// poll that drains it is this process's scheduling, not
/// the asserting client's: a takeover and a copy queued
/// through the same idle period drain with the same gap.
/// `MULTIPLE` and a `SAVE_TARGETS` entry in
/// `TARGETS` are the same toolkit trait (Chromium/Qt list
/// them, Firefox/GTK owners may not, and a daemon on the
/// same toolkit lists them too), and the `SAVE_TARGETS`
/// conversion itself is sent by an exiting owner to the
/// `CLIPBOARD_MANAGER` owner, so a third party cannot
/// observe it and a non-claiming daemon never uses it.
/// The owner window's `WM_CLASS` / `WM_NAME` /
/// `_NET_WM_PID` are usually absent on the unmapped
/// helper windows both classes assert from — and
/// `_NET_WM_PID` where present only restates, spoofably,
/// the pid XRes already reports authoritatively — and
/// where present they only support a
/// known-daemon denylist: a script preserver runs under
/// the same `xclip` / interpreter names as a genuine
/// script copy, names are spoofable, and a genuine
/// history pick from a named daemon would be suppressed
/// on its name alone. The rest of the owner window's
/// state is the same trait one level down: map state,
/// geometry, parent, window type and the property list
/// itself are unmapped-helper shapes both classes assert
/// from, and where they differ they only fingerprint a
/// toolkit. Process identity past the pid — executable,
/// command line, start time, parent, XRes resource
/// counts, other selections owned, a `PRIMARY`
/// co-assertion beside `CLIPBOARD` — is a denylist or a
/// heuristic with the same mirror: a script preserver
/// and a script copy run under the same interpreter, a
/// long-running editor and a long-running daemon have
/// the same age, and terminals set both selections on a
/// genuine copy just as sync daemons do. Conversion
/// behaviour separates nothing either: answer latency,
/// `INCR` chunking, `MULTIPLE` support and refusal
/// patterns are toolkit traits, and an owner advertising
/// a rich format it then refuses is an inconsistent
/// owner, which a genuine copy with a failing format
/// generator produces too. Rich bytes past `text/html`
/// cannot extend the differing-bytes proof: an image
/// preserver commonly re-encodes the pixels it fetched,
/// and a `text/uri-list` can be re-synthesised from the
/// text with different escaping, so differing bytes
/// there are a transformation shape, while byte-identical
/// rich formats are a genuine re-copy of the same source
/// selection verbatim. The fetch a preserver makes from
/// the anchored owner before asserting is not observable
/// by a third party short of recording other clients'
/// protocol traffic, which is disproportionate here and
/// still mirrored by a paste followed by a re-copy of
/// the pasted text; and a periodic re-assertion's
/// regularity is a script copy's shape as much as a
/// daemon's. Time since the owner's death has
/// no safe bound past the grace window: a loaded daemon
/// asserting seconds later and a user or script copying
/// seconds after the death are the same shape, so any
/// longer window trades one residual for the other
/// one-for-one. What remains after the rich subset is
/// the identical shape itself: text-only contents (or a
/// rich subset, or byte-identical rich formats) asserted
/// with identical text — a terminal re-copy and a
/// text-only preserver produce it verbatim; an assertion
/// whose pid cannot be resolved while a manager is present
/// (owner already exited, remote client) is likewise
/// suppressed rather
/// than counted, since only a positively different pid is
/// proof of a copy; pid identity is resolved at drain time,
/// so a manager that claimed, took over, exited and had its
/// window id reused by a different process before the next
/// poll can misclassify that one takeover, and a learned
/// preserver pid later reused by another process suppresses
/// that process's copies until evicted; and an owner dying
/// with no manager to preserve the contents does not move
/// the count (counting the destroy would false-positive
/// the preserve sequence, where the manager asserts after
/// the owner exits — the empty clipboard is visible on the
/// text channel instead).
///
/// Degrades to `None` — the text-only checks, exactly as
/// before — when the server lacks XFixes selection notify or
/// XRes 1.2 client pids (without pids a multi-window manager
/// cannot be told from a copy, so the counter is not offered
/// at all rather than offered unsafely), when the connection
/// fails, and (gated by the caller) outside a real X11
/// session: on Wayland the portal exposes no counter, and
/// under XWayland the bridge window's assertions cannot be
/// told from a compositor-side persist takeover. The count
/// survives a watcher reconnect, so a recreated watcher can
/// only miss assertions from the gap, never invent one.
pub(crate) struct ClipboardChangeCounter {
    state: CounterState,
    watcher: Option<CounterWatcher>,
}

impl ClipboardChangeCounter {
    pub(crate) fn new() -> Self {
        Self {
            state: CounterState::default(),
            watcher: None,
        }
    }

    /// Drain queued selection events and return the count, or
    /// `None` when no watcher could be established / the
    /// connection died (the next poll retries; failures are
    /// not cached, matching the clipboard itself).
    pub(crate) fn counter(&mut self) -> Option<u64> {
        if self.watcher.is_none() {
            self.watcher = CounterWatcher::new(&mut self.state);
        }
        let watcher = self.watcher.as_mut()?;
        if watcher.drain(&mut self.state).is_err() {
            // Connection died mid-drain: this poll is no
            // evidence either way. The count already folded in
            // is kept, so the next poll's value still differs
            // from a pre-death baseline if a genuine assertion
            // was among the events drained.
            self.watcher = None;
            return None;
        }
        // Fingerprint the anchored contents while their owner
        // is still current, so a later takeover/copy can be
        // told apart by the text it serves. Best-effort and
        // bounded; failure only loses that refinement.
        if let Some(watcher) = self.watcher.as_mut() {
            watcher.capture_fingerprint(&self.state);
        }
        // The count is about to be exposed as a baseline or
        // compared against one: a slow `CLIPBOARD_MANAGER`
        // claim recognised after this point must not
        // un-count an assertion already included in it.
        self.state.expose();
        Some(self.state.count)
    }
}

/// One selection-owner observation, reduced from an XFixes
/// `SelectionNotify` event for the pure classification below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionChange {
    /// The `CLIPBOARD_MANAGER` selection, not `CLIPBOARD`.
    manager_selection: bool,
    kind: SelectionChangeKind,
    /// Asserting owner window for `SetOwner` (`0` = cleared);
    /// always `0` for `OwnerGone` (the server reports no owner
    /// there, verified under Xvfb).
    owner: u32,
    /// Server timestamp (milliseconds, wrapping) of the
    /// event: what makes the takeover timing pattern visible
    /// at drain time, however long the queue sat idle.
    timestamp: u32,
    /// Text-fingerprint verdict for a `CLIPBOARD` assertion,
    /// computed by the watcher only when the assertion was
    /// still the current owner at drain time and a fresh
    /// fingerprint of the anchored contents exists (see
    /// [`ClipboardChangeCounter`]). `Unknown` everywhere
    /// else, which keeps the timing rules authoritative.
    content: ContentVerdict,
    /// The assertion serves text identical to the anchored
    /// contents and its reported `TIMESTAMP` acquisition
    /// time proves a preserve (see [`preserved_acquisition`]
    /// and [`preserved_trigger_time`]): either the anchored
    /// owner's exact acquisition time for a strictly later
    /// assertion, which a genuine later copy cannot report
    /// — its acquisition is its own copy moment — or the
    /// anchored assertion's exact event millisecond for an
    /// assertion past the grace window, the stamp of a
    /// preserver reacting to that event. Only ever set
    /// beside `TextMatches`.
    preserved_timestamp: bool,
}

/// How the contents an assertion serves compare with the
/// fingerprint of the anchored contents it might be
/// preserving. Asymmetric by design: `ContentsDiffers`
/// (different text, different `text/html` bytes, or an
/// added `image/*` format) is positive evidence the
/// contents changed, `TextMatches` is only ever used
/// after the anchored owner died, where
/// identical text reappearing is a preserve rather than
/// the same-text re-copy the counter exists to see, or
/// from a process already carrying a preserver strike,
/// whose pattern history separates its slow identical-
/// text takeover from that re-copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ContentVerdict {
    #[default]
    Unknown,
    TextMatches,
    ContentsDiffers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionChangeKind {
    SetOwner,
    /// Owner window destroyed or owner client closed.
    OwnerGone,
}

/// Grace window (server milliseconds) in which an assertion
/// by a different owner after an owner death or a counted
/// assertion is read as a preserving takeover rather than a
/// copy. A daemon preserving contents it already holds only
/// has to react to the XFixes event and assert; one taking
/// over immediately must first read the contents, which for
/// text is a few local round-trips. Half a second covers
/// both with wide margin on a loaded desktop, while a
/// genuine different-owner copy inside it — the false
/// negative this buys — needs a sub-half-second copy after
/// the triggering assertion, which a user cannot make by
/// hand after the dance's own write and which the text
/// channel still catches whenever the text differs.
const TAKEOVER_GRACE_MS: u32 = 500;

/// Grace-suppressed assertions after which a process is
/// learned as a preserver and suppressed even outside the
/// grace window. Three daemon-pattern assertions (each
/// within the grace window of a death or a counted
/// assertion by another owner) is not a shape genuine
/// copying produces; below it, a slow re-assertion still
/// counts unless its text is identical to the anchored
/// contents, so learning never suppresses a process on
/// the strength of one ambiguous assertion alone — the
/// strike plus the identical text is the second signal.
const PRESERVER_STRIKES: u32 = 3;

/// Learned/learning preserver pids retained. A desktop has
/// at most a couple of clipboard daemons; the cap only
/// bounds stale pids (a dead preserver's pid can be reused
/// by an unrelated process, whose copies would then be
/// suppressed until eviction).
const MAX_PRESERVERS: usize = 8;

/// Largest text the fingerprint reads, decoded. Past it the
/// fingerprint is simply absent and the timing rules alone
/// classify the assertion; the cap keeps a poll from
/// materializing a huge selection just to hash it.
const FINGERPRINT_MAX_BYTES: usize = 1024 * 1024;

/// Total budget for one fingerprint read (anchor capture or
/// candidate verdict). Owners answer a conversion from
/// memory; one that cannot answer inside this is treated
/// as unreadable rather than stalling the poll — the
/// dance's own text reads keep their far larger budget.
const FINGERPRINT_READ_TIMEOUT: Duration = Duration::from_millis(200);

/// How old an anchor fingerprint may be for an identical-
/// text assertion after the owner's death to read as a
/// preserve. The bound is what separates a preserve during
/// the dance that captured the fingerprint from a daemon
/// restoring long-dead contents during a later dance,
/// whose snapshot never held them and must not overwrite
/// them uncounted. It only ever withholds the suppression:
/// a stale fingerprint counts the assertion, as before.
const FINGERPRINT_FRESH: Duration = Duration::from_secs(30);

/// One counted `CLIPBOARD` assertion, remembered as the
/// takeover-grace anchor and, while it is the only counted
/// assertion since the count was last exposed, as the
/// slow-claim un-count candidate.
#[derive(Clone, Copy)]
struct CountedAssertion {
    owner: u32,
    /// Resolved at classification time when the drain
    /// classified it; `None` for a clear, an unresolvable
    /// owner, or an assertion counted without classification
    /// after an earlier counted assertion in the same drain.
    pid: Option<u32>,
    timestamp: u32,
}

/// Counted assertions since the count was last exposed.
#[derive(Clone, Copy)]
enum Unexposed {
    None,
    Sole(CountedAssertion),
    /// More than one: a slow claim can no longer restore
    /// the exposed value by un-counting one takeover, since
    /// the count differs from every earlier baseline either
    /// way.
    Multiple,
}

/// The counter's classification state: the count, who the
/// clipboard manager currently is (learned from the
/// `CLIPBOARD_MANAGER` event stream in assertion order),
/// the takeover-grace anchors, and the preserver processes
/// learned from grace-suppressed assertions.
struct CounterState {
    count: u64,
    manager_owner: Option<u32>,
    manager_pid: Option<u32>,
    /// Last counted assertion: an assertion by a different
    /// owner within the grace window after it is a takeover
    /// of the contents it asserted. Suppressed assertions
    /// never move this anchor, so a preserver re-asserting
    /// in a chain cannot extend the window past the grace
    /// bound from the counted assertion.
    last_counted: Option<CountedAssertion>,
    /// When the owner last died. Retained across suppressed
    /// assertions (a preserver may assert more than once
    /// while preserving) but only ever suppresses inside
    /// the grace window from the death itself; a counted
    /// assertion supersedes it.
    owner_gone_at: Option<u32>,
    unexposed: Unexposed,
    /// `(pid, grace-suppressed assertions)`, oldest first.
    preservers: Vec<(u32, u32)>,
    /// This process: its assertions (the dance's clear /
    /// write / restore, an editor copy) are never a
    /// takeover, and anchoring the grace window on them is
    /// what suppresses a daemon re-owning the dance's own
    /// contents.
    own_pid: u32,
}

impl Default for CounterState {
    fn default() -> Self {
        Self {
            count: 0,
            manager_owner: None,
            manager_pid: None,
            last_counted: None,
            owner_gone_at: None,
            unexposed: Unexposed::None,
            preservers: Vec::new(),
            own_pid: std::process::id(),
        }
    }
}

/// Whether `timestamp` is within `grace_ms` after `anchor`
/// in wrapping server time. An out-of-order timestamp reads
/// as a near-full wrap and is never within grace.
fn within_grace(timestamp: u32, anchor: u32, grace_ms: u32) -> bool {
    timestamp.wrapping_sub(anchor) <= grace_ms
}

impl CounterState {
    /// The count is being exposed to a caller: a slow
    /// `CLIPBOARD_MANAGER` claim recognised later must not
    /// un-count an assertion a baseline may now include.
    fn expose(&mut self) {
        self.unexposed = Unexposed::None;
    }

    /// Record a counted assertion and its anchors.
    fn record_counted(&mut self, assertion: CountedAssertion) {
        self.count += 1;
        self.last_counted = Some(assertion);
        self.owner_gone_at = None;
        self.unexposed = match self.unexposed {
            Unexposed::None => Unexposed::Sole(assertion),
            _ => Unexposed::Multiple,
        };
    }

    /// A grace-suppressed assertion by `pid`: evidence the
    /// process preserves contents, counted toward learning
    /// it as a preserver.
    fn note_preserver_strike(&mut self, pid: u32) {
        if pid == self.own_pid {
            return;
        }
        if let Some(entry) = self.preservers.iter_mut().find(|(p, _)| *p == pid) {
            entry.1 = entry.1.saturating_add(1);
            return;
        }
        if self.preservers.len() >= MAX_PRESERVERS {
            self.preservers.remove(0);
        }
        self.preservers.push((pid, 1));
    }

    /// Grace/death-suppressed assertions recorded for
    /// `pid`: pattern history, short of learned.
    fn preserver_strikes(&self, pid: Option<u32>) -> u32 {
        pid.filter(|&pid| pid != self.own_pid)
            .and_then(|pid| {
                self.preservers
                    .iter()
                    .find(|&&(p, _)| p == pid)
                    .map(|&(_, strikes)| strikes)
            })
            .unwrap_or(0)
    }

    fn is_learned_preserver(&self, pid: Option<u32>) -> bool {
        self.preserver_strikes(pid) >= PRESERVER_STRIKES
    }

    /// The manager identity was just learned (claim event,
    /// or seeded from the current owner on watcher
    /// reconnect). If the only counted assertion since the
    /// count was last exposed was by the manager process,
    /// it was a takeover that preceded the claim — the
    /// slow-claim shape — and un-counting it restores the
    /// exposed value before any baseline can include it.
    /// Pid identity is required, not the window: window ids
    /// are reused, and the serving window commonly differs
    /// from the claiming one anyway.
    fn note_manager_claimed(&mut self) {
        let Unexposed::Sole(assertion) = self.unexposed else {
            return;
        };
        if assertion.pid.is_none()
            || assertion.pid != self.manager_pid
            || assertion.pid == Some(self.own_pid)
        {
            return;
        }
        self.count -= 1;
        self.unexposed = Unexposed::None;
        if self.last_counted.is_some_and(|last| {
            last.owner == assertion.owner && last.timestamp == assertion.timestamp
        }) {
            // The grace anchor was the takeover itself; the
            // assertion it preserved is no longer known.
            self.last_counted = None;
        }
        if let Some(pid) = assertion.pid {
            self.note_preserver_strike(pid);
        }
    }

    /// Fold one observation in; returns whether it moved the
    /// count. `classify` gates the pid lookups: once a drain
    /// has counted one genuine assertion the rest need no
    /// classification (see [`ClipboardChangeCounter`]), so
    /// the caller passes `false` and takeover assertions then
    /// merely add to a magnitude nobody reads.
    fn observe(
        &mut self,
        change: SelectionChange,
        classify: bool,
        pid_of: &mut impl FnMut(u32) -> Option<u32>,
    ) -> bool {
        if change.manager_selection {
            match change.kind {
                SelectionChangeKind::SetOwner if change.owner != 0 => {
                    self.manager_owner = Some(change.owner);
                    self.manager_pid = pid_of(change.owner);
                    self.note_manager_claimed();
                }
                // Cleared, or the manager's window/client died:
                // no manager to suppress takeovers for until
                // one claims the selection again.
                _ => {
                    self.manager_owner = None;
                    self.manager_pid = None;
                }
            }
            return false;
        }
        match change.kind {
            // Owner died: not counted. With a manager, the
            // preserving assertion follows and is suppressed;
            // without one the clipboard is empty, which the
            // text channel already sees. Counting the death
            // would false-positive every preserve sequence
            // where the manager asserts after the exit. The
            // timestamp anchors the preserve grace window
            // for a manager that never claims.
            SelectionChangeKind::OwnerGone => {
                self.owner_gone_at = Some(change.timestamp);
                false
            }
            // Cleared to no owner: a replacement (a manager
            // takeover never asserts `None`); the dance's own
            // clear lands here and is re-baselined after.
            SelectionChangeKind::SetOwner if change.owner == 0 => {
                self.record_counted(CountedAssertion {
                    owner: 0,
                    pid: None,
                    timestamp: change.timestamp,
                });
                true
            }
            SelectionChangeKind::SetOwner => {
                if Some(change.owner) == self.manager_owner {
                    // The claiming window itself serving the
                    // contents: a manager takeover, and a
                    // preserver strike for its process, so a
                    // slow identical-text re-assertion after
                    // it releases the manager selection is
                    // suppressed by pattern history instead
                    // of counting as a fresh copy.
                    if let Some(pid) = self.manager_pid {
                        self.note_preserver_strike(pid);
                    }
                    return false;
                }
                // Takeover timing pattern: within the grace
                // window after the owner died, or after the
                // last counted assertion by a different
                // owner. The same owner re-asserting is the
                // same-text re-copy and always counts.
                let within_death_grace = self
                    .owner_gone_at
                    .is_some_and(|gone| within_grace(change.timestamp, gone, TAKEOVER_GRACE_MS));
                let within_anchor_grace = self.last_counted.is_some_and(|last| {
                    within_grace(change.timestamp, last.timestamp, TAKEOVER_GRACE_MS)
                });
                let grace_candidate = within_death_grace
                    || self
                        .last_counted
                        .is_some_and(|last| change.owner != last.owner && within_anchor_grace);
                // Identical text reappearing after the
                // anchored owner died, with no counted
                // assertion since (a counted one clears the
                // death anchor): a preserve however slow,
                // when the watcher could attribute the text
                // to this assertion. Without the death, the
                // same shape is the genuine same-text
                // re-copy and must count. A reused window id
                // (a preserver starting after the death can
                // inherit the dead owner's id) is separated
                // from a same-owner re-copy by pid below, so
                // the shape alone does not require a
                // different window.
                let death_preserve = change.content == ContentVerdict::TextMatches
                    && self.owner_gone_at.is_some()
                    && self.last_counted.is_some();
                let mut resolved: Option<Option<u32>> = None;
                if classify
                    && (self.manager_owner.is_some()
                        || grace_candidate
                        || death_preserve
                        || change.content != ContentVerdict::Unknown
                        || !self.preservers.is_empty())
                {
                    let owner_pid = pid_of(change.owner);
                    resolved = Some(owner_pid);
                    // Manager identity first: it suppresses
                    // even this process's assertion when this
                    // process is the manager, and an own
                    // assertion beside a manager whose pid
                    // cannot be resolved stays suppressed as
                    // before (the manager's takeover is
                    // suppressed by the same rule, so the
                    // dance needs no grace anchor then).
                    if let Some(manager_owner) = self.manager_owner {
                        // The claim-time pid lookup may have
                        // failed transiently; retry it here,
                        // while the manager is by construction
                        // still the manager.
                        if self.manager_pid.is_none() {
                            self.manager_pid = pid_of(manager_owner);
                        }
                        // Only a positively different pid is a
                        // copy. An unresolvable pid on either
                        // side (owner already exited, remote
                        // client, manager in another pid
                        // namespace) cannot be told from the
                        // manager's other window, and a missed
                        // same-text copy — the old text-only
                        // behaviour — is safer than reading a
                        // preserving takeover as a copy and
                        // skipping the dance's paste/restore.
                        match (self.manager_pid, owner_pid) {
                            (Some(manager_pid), Some(pid)) if pid != manager_pid => {}
                            (Some(manager_pid), Some(pid)) if pid == manager_pid => {
                                // Positively the manager process
                                // taking over from another of its
                                // windows: suppressed, and a
                                // preserver strike for when it
                                // no longer holds the manager
                                // selection (see the same-window
                                // takeover above). An unresolvable
                                // pid earns none: it cannot be
                                // attributed.
                                self.note_preserver_strike(pid);
                                return false;
                            }
                            _ => return false,
                        }
                    }
                    // This process's own assertion is never a
                    // takeover; counting it anchors the grace
                    // window on the dance's clear/write.
                    if owner_pid != Some(self.own_pid) {
                        if self.is_learned_preserver(owner_pid) {
                            return false;
                        }
                        // Another window of the counted
                        // assertion's process is that process
                        // copying again, not a daemon
                        // preserving its contents.
                        let same_process = owner_pid.is_some()
                            && owner_pid == self.last_counted.and_then(|last| last.pid);
                        // The anchored window id itself,
                        // reused by a positively different
                        // process, is a different owner for
                        // the timing pattern too; the same
                        // window and process re-asserting is
                        // the same-text re-copy and counts.
                        let different_client = self.last_counted.is_some_and(|last| {
                            change.owner != last.owner
                                || (owner_pid.is_some()
                                    && last.pid.is_some()
                                    && owner_pid != last.pid)
                        });
                        let grace_effective =
                            within_death_grace || (different_client && within_anchor_grace);
                        if grace_effective
                            && change.content != ContentVerdict::ContentsDiffers
                            && !same_process
                        {
                            if let Some(pid) = owner_pid {
                                self.note_preserver_strike(pid);
                            }
                            return false;
                        }
                        if death_preserve && different_client && !same_process {
                            if let Some(pid) = owner_pid {
                                self.note_preserver_strike(pid);
                            }
                            return false;
                        }
                        // Slow immediate takeover while the
                        // anchored owner is still alive:
                        // identical text from a process with
                        // preserver pattern history. Without
                        // the strike this shape is the
                        // genuine same-text re-copy and
                        // counts (pinned); with it, pattern
                        // plus identical text suppresses and
                        // earns the next strike toward
                        // learned. Different text from the
                        // same process still counts above
                        // this rule's reach, and the anchored
                        // process re-copying its own text
                        // (same window or same process) is
                        // exempt, so the same-text signal
                        // survives for the process that
                        // asserted the anchored contents.
                        if change.content == ContentVerdict::TextMatches
                            && different_client
                            && !same_process
                            && self.preserver_strikes(owner_pid) >= 1
                        {
                            if let Some(pid) = owner_pid {
                                self.note_preserver_strike(pid);
                            }
                            return false;
                        }
                        // Slow takeover by a process with no
                        // strike yet, separated by the
                        // acquisition time it reports: identical
                        // text plus the anchored owner's exact
                        // `TIMESTAMP` for a strictly later
                        // assertion is a preserve that kept the
                        // original acquisition time, where a
                        // genuine copy acquires at its own
                        // moment and reports that (or refuses
                        // `TIMESTAMP`, or reports a fresh
                        // takeover time — all no evidence, and
                        // the assertion counts as before).
                        // Same window / same process re-copying
                        // its own anchored text stays exempt,
                        // as above.
                        if change.preserved_timestamp
                            && change.content == ContentVerdict::TextMatches
                            && different_client
                            && !same_process
                        {
                            if let Some(pid) = owner_pid {
                                self.note_preserver_strike(pid);
                            }
                            return false;
                        }
                    }
                }
                // Resolve the pid for the grace anchor /
                // slow-claim candidate when classification
                // did not already: at most one lookup per
                // drain, since a counted assertion ends
                // classification for the rest of it.
                let pid = match resolved {
                    Some(pid) => pid,
                    None if classify => pid_of(change.owner),
                    None => None,
                };
                self.record_counted(CountedAssertion {
                    owner: change.owner,
                    pid,
                    timestamp: change.timestamp,
                });
                true
            }
        }
    }
}

/// Cap on events folded in per poll: a selection-sync tool
/// re-asserting in a loop while the host idles must not make
/// the next poll drain an unbounded queue. Past the cap the
/// remainder folds in at the next poll; a genuine assertion
/// left queued past a baseline taken at the cap is a missed
/// detection, never an invented one.
const MAX_COUNTER_EVENTS_PER_DRAIN: usize = 100_000;

/// Hash of the text the last counted assertion served,
/// captured at a poll while it was still the current
/// owner and tagged with that assertion so a later anchor
/// never inherits it. The text itself is never stored.
#[derive(Clone)]
struct TextFingerprint {
    owner: u32,
    timestamp: u32,
    hash: u64,
    len: usize,
    captured: Instant,
    /// Rich-format fingerprint captured beside the text,
    /// when the anchored owner answered `TARGETS`.
    rich: Option<RichFingerprint>,
    /// The anchored owner's `TIMESTAMP` acquisition time,
    /// when it served one (non-zero). A later assertion
    /// serving identical text and reporting this exact
    /// value preserved the original acquisition time (see
    /// [`preserved_acquisition`]).
    acquired: Option<u32>,
}

/// The rich formats the anchored owner offered, reduced
/// to the subset a candidate can prove a contents change
/// against (see [`ClipboardChangeCounter`]): which of
/// `text/html` / `image/*` were offered, and the hash of
/// the `text/html` bytes when they could be read.
#[derive(Clone)]
struct RichFingerprint {
    offered: Vec<u32>,
    html: Option<(u64, usize)>,
}

/// Image formats whose addition to the anchored contents
/// proves a change: unlike text spellings, `text/html`
/// or `text/uri-list`, an image cannot be synthesised
/// from the anchored text by a preserver serving what it
/// fetched.
const RICH_IMAGE_TARGETS: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/bmp",
    "image/tiff",
    "image/gif",
    "image/webp",
];

/// Whether a candidate's rich formats prove its contents
/// differ from the anchored ones: an `image/*` format the
/// anchor never offered, or `text/html` bytes differing
/// from the anchor's own. A subset (missing formats), an
/// added text spelling / `text/html` / `text/uri-list`
/// (synthesisable from plain text), and byte-identical
/// `text/html` prove nothing — a preserver and a genuine
/// plain-text copy both produce those shapes.
fn rich_contents_differ(
    anchor: &RichFingerprint,
    candidate_targets: &[u32],
    candidate_html: Option<(u64, usize)>,
    html_atom: u32,
    image_atoms: &[u32],
) -> bool {
    if candidate_targets
        .iter()
        .any(|target| image_atoms.contains(target) && !anchor.offered.contains(target))
    {
        return true;
    }
    candidate_targets.contains(&html_atom)
        && anchor.offered.contains(&html_atom)
        && matches!((anchor.html, candidate_html),
            (Some(anchored), Some(candidate)) if anchored != candidate)
}

/// Whether a candidate reporting `candidate_acquired` as
/// its `TIMESTAMP` acquisition time, asserted at
/// `assertion_timestamp`, preserved the anchored owner's
/// acquisition time `anchor_acquired` rather than acquiring
/// the selection itself. `TIMESTAMP` is when the owner
/// acquired the selection: a genuine copy acquires at its
/// copy moment — strictly after the anchored assertion it
/// follows — and reports that moment (the triggering
/// event's time, or the assertion time itself), so it
/// cannot report the anchor's exact millisecond. A
/// preserver that keeps the original acquisition time
/// reports exactly that, for an assertion strictly later.
/// Everything else is no evidence either way and returns
/// `false`: either side refusing `TIMESTAMP` (support is a
/// toolkit trait), a zero value (`CurrentTime`, never a
/// real acquisition), a differing value (a preserver
/// asserting with a fresh time is indistinguishable from a
/// copy), the same millisecond (a copy in the anchor's own
/// millisecond reports it naturally), and an assertion
/// more than half the wrapping clock range after the
/// acquisition, where before/after is ambiguous.
fn preserved_acquisition(
    anchor_acquired: Option<u32>,
    candidate_acquired: Option<u32>,
    assertion_timestamp: u32,
) -> bool {
    let (Some(anchor), Some(candidate)) = (anchor_acquired, candidate_acquired) else {
        return false;
    };
    anchor != 0
        && candidate == anchor
        && matches!(assertion_timestamp.wrapping_sub(anchor), 1..0x8000_0000)
}

/// Whether a candidate reporting `candidate_acquired` as
/// its `TIMESTAMP` acquisition time, asserted at
/// `assertion_timestamp`, stamped its assertion with the
/// anchored assertion's own event time
/// `anchor_assertion` — the shape of a preserver reacting
/// to that event (toolkits stamp an assertion made while
/// handling an event with the event's time) whose fetch
/// delayed the assertion past the grace window. Only the
/// exact millisecond separates: a neighbouring value is
/// a genuine copy triggered beside the anchor, or a
/// preserver stamping its fetch start, and both count; a
/// fresh value at the assertion is the copy shape
/// verbatim; an old, future or zero value is a broken
/// `TIMESTAMP` owner. Inside the grace window the timing
/// rule already suppresses, so this proof is only claimed
/// past it, where a genuine mirror needs its triggering
/// event in the anchor's exact millisecond and its
/// assertion then delayed past the window. The caller
/// additionally requires identical text and the anchored
/// owner still alive: past a death, the fresh-fingerprint
/// death rule governs and a stale restore must count.
fn preserved_trigger_time(
    candidate_acquired: Option<u32>,
    anchor_assertion: u32,
    assertion_timestamp: u32,
) -> bool {
    candidate_acquired == Some(anchor_assertion)
        && anchor_assertion != 0
        && matches!(
            assertion_timestamp.wrapping_sub(anchor_assertion),
            delta if delta > TAKEOVER_GRACE_MS && delta < 0x8000_0000
        )
}

struct CounterWatcher {
    conn: RustConnection,
    root: u32,
    clipboard: u32,
    manager_selection: u32,
    /// Requestor window for fingerprint conversions, kept
    /// apart from the XFixes subscription window so an
    /// aborted `INCR` transfer can destroy it (the abort
    /// signal) without losing the subscription.
    req_win: u32,
    property: u32,
    incr: u32,
    /// `(atom, latin1)` text formats tried for a
    /// fingerprint, in the capped reader's order, trimmed
    /// to the spellings owners actually serve.
    formats: Vec<(u32, bool)>,
    /// `TARGETS`, `text/html` and the [`RICH_IMAGE_TARGETS`]
    /// atoms, for the rich-format fingerprint.
    targets_atom: u32,
    timestamp_atom: u32,
    html_atom: u32,
    image_atoms: Vec<u32>,
    /// XFixes observations that arrived while a fingerprint
    /// conversion was waiting on its owner; folded in at
    /// the next drain, in order, rather than dropped.
    pending: Vec<SelectionChange>,
    fingerprint: Option<TextFingerprint>,
    /// Assertion `(owner, timestamp)` whose fingerprint
    /// capture was already attempted, so a slow or
    /// non-text owner is not re-asked at every poll.
    capture_attempted: Option<(u32, u32)>,
}

impl CounterWatcher {
    /// Connect and subscribe to both selections, seeding the
    /// manager identity from the current `CLIPBOARD_MANAGER`
    /// owner. `None` when XFixes selection notify or XRes 1.2
    /// pids are unavailable, or any setup step fails — the
    /// counter is simply not offered then.
    fn new(state: &mut CounterState) -> Option<Self> {
        use x11rb::protocol::res::ConnectionExt as _;
        use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen_num)?.root;
        let win = conn.generate_id().ok()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .ok()?;
        let intern = |name: &str| -> Option<u32> {
            conn.intern_atom(false, name.as_bytes())
                .ok()?
                .reply()
                .ok()
                .map(|reply| reply.atom)
        };
        let clipboard = intern("CLIPBOARD")?;
        let manager_selection = intern("CLIPBOARD_MANAGER")?;
        let property = intern("OPENRECORDER_CLIPBOARD_FINGERPRINT")?;
        let incr = intern("INCR")?;
        let mut formats = Vec::new();
        for (name, latin1) in [
            ("UTF8_STRING", false),
            ("text/plain;charset=utf-8", false),
            ("STRING", true),
        ] {
            formats.push((intern(name)?, latin1));
        }
        let targets_atom = intern("TARGETS")?;
        let timestamp_atom = intern("TIMESTAMP")?;
        let html_atom = intern("text/html")?;
        let mut image_atoms = Vec::new();
        for name in RICH_IMAGE_TARGETS {
            image_atoms.push(intern(name)?);
        }
        let req_win = conn.generate_id().ok()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            req_win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            // PropertyChange is how INCR chunks announce
            // themselves on this window.
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?;
        // Selection-owner notify needs XFixes 3+; the reply is
        // the server's version, so ask for the newest known
        // and check what came back.
        let xfixes = conn.xfixes_query_version(6, 0).ok()?.reply().ok()?;
        if xfixes.major_version < 3 {
            return None;
        }
        // Client pids need XRes 1.2 (`QueryClientIds`).
        let res = conn.res_query_version(1, 2).ok()?.reply().ok()?;
        if res.server_major < 1 || (res.server_major == 1 && res.server_minor < 2) {
            return None;
        }
        let mask = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE;
        // Subscribe before seeding the manager identity, so a
        // claim landing during setup is queued and replayed
        // in order at the first drain rather than missed.
        conn.xfixes_select_selection_input(win, clipboard, mask)
            .ok()?
            .check()
            .ok()?;
        conn.xfixes_select_selection_input(win, manager_selection, mask)
            .ok()?
            .check()
            .ok()?;
        conn.flush().ok()?;
        let watcher = Self {
            conn,
            root,
            clipboard,
            manager_selection,
            req_win,
            property,
            incr,
            formats,
            targets_atom,
            timestamp_atom,
            html_atom,
            image_atoms,
            pending: Vec::new(),
            fingerprint: None,
            capture_attempted: None,
        };
        let manager_owner = watcher
            .conn
            .get_selection_owner(manager_selection)
            .ok()?
            .reply()
            .ok()?
            .owner;
        state.manager_owner = (manager_owner != 0).then_some(manager_owner);
        state.manager_pid = state.manager_owner.and_then(|owner| watcher.pid_of(owner));
        // A manager that claimed during a watcher gap is a
        // slow claim like any other: un-count its takeover
        // if the count was never exposed with it included.
        state.note_manager_claimed();
        Some(watcher)
    }

    /// Local-client pid owning `window`, via XRes. `None` for
    /// a dead/reused window, a remote client, or a failed
    /// query — with a manager present that suppresses the
    /// assertion rather than counting it (see
    /// [`CounterState::observe`]).
    fn pid_of(&self, window: u32) -> Option<u32> {
        use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
        let reply = self
            .conn
            .res_query_client_ids(&[ClientIdSpec {
                client: window,
                mask: ClientIdMask::LOCAL_CLIENT_PID,
            }])
            .ok()?
            .reply()
            .ok()?;
        reply
            .ids
            .first()
            .and_then(|value| value.value.first().copied())
            .filter(|&pid| pid != 0)
    }

    fn current_owner(&self, selection: u32) -> Option<u32> {
        self.conn
            .get_selection_owner(selection)
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.owner)
    }

    fn cached_pid(
        &self,
        cache: &mut std::collections::HashMap<u32, Option<u32>>,
        window: u32,
    ) -> Option<u32> {
        if let Some(&pid) = cache.get(&window) {
            return pid;
        }
        let pid = self.pid_of(window);
        cache.insert(window, pid);
        pid
    }

    /// Reduce an XFixes event to an observation, or `None`
    /// for a selection this watcher does not follow.
    fn observe_event(
        &self,
        event: &x11rb::protocol::xfixes::SelectionNotifyEvent,
    ) -> Option<SelectionChange> {
        use x11rb::protocol::xfixes::SelectionEvent;
        let manager_selection = if event.selection == self.manager_selection {
            true
        } else if event.selection == self.clipboard {
            false
        } else {
            return None;
        };
        Some(SelectionChange {
            manager_selection,
            kind: if event.subtype == SelectionEvent::SET_SELECTION_OWNER {
                SelectionChangeKind::SetOwner
            } else {
                SelectionChangeKind::OwnerGone
            },
            owner: event.owner,
            timestamp: event.timestamp,
            content: ContentVerdict::Unknown,
            preserved_timestamp: false,
        })
    }

    /// Capture the anchored contents' text fingerprint
    /// while the anchored owner is still current. One
    /// attempt per assertion: a slow, oversize or non-text
    /// owner simply leaves the timing rules in charge.
    fn capture_fingerprint(&mut self, state: &CounterState) {
        let Some(anchor) = state.last_counted else {
            return;
        };
        if anchor.owner == 0
            || self
                .fingerprint
                .as_ref()
                .is_some_and(|fp| fp.owner == anchor.owner && fp.timestamp == anchor.timestamp)
            || self.capture_attempted == Some((anchor.owner, anchor.timestamp))
            || self.current_owner(self.clipboard) != Some(anchor.owner)
        {
            return;
        }
        self.capture_attempted = Some((anchor.owner, anchor.timestamp));
        let pending_before = self.pending.len();
        let Some((hash, len)) = self.read_text_fingerprint() else {
            return;
        };
        let rich = self.capture_rich_fingerprint();
        let acquired = self.read_acquisition_timestamp();
        // Ownership moved while the owner was answering:
        // the contents read may not be the anchor's.
        if self.pending[pending_before..]
            .iter()
            .any(|change| !change.manager_selection)
        {
            return;
        }
        self.fingerprint = Some(TextFingerprint {
            owner: anchor.owner,
            timestamp: anchor.timestamp,
            hash,
            len,
            captured: Instant::now(),
            rich,
            acquired,
        });
    }

    /// Fingerprint verdict for one assertion, when it can
    /// be attributed soundly: a fingerprint of the anchored
    /// contents exists, the assertion is a candidate
    /// (inside the grace window, after the anchored owner's
    /// death with a fresh fingerprint, or from a process
    /// carrying a preserver strike, whose slow identical-
    /// text takeover the verdict can suppress), it is not
    /// the manager's / a learned preserver's / this
    /// process's own assertion, and it is still the current
    /// owner, so the text read is the text it serves.
    /// Anything else is `Unknown` and the timing rules
    /// classify it exactly as before.
    fn content_verdict(
        &mut self,
        state: &CounterState,
        change: &SelectionChange,
        pid_cache: &mut std::collections::HashMap<u32, Option<u32>>,
    ) -> (ContentVerdict, bool) {
        let (Some(fp), Some(anchor)) = (self.fingerprint.clone(), state.last_counted) else {
            return (ContentVerdict::Unknown, false);
        };
        if fp.owner != anchor.owner
            || fp.timestamp != anchor.timestamp
            || Some(change.owner) == state.manager_owner
        {
            return (ContentVerdict::Unknown, false);
        }
        let grace_candidate = state
            .owner_gone_at
            .is_some_and(|gone| within_grace(change.timestamp, gone, TAKEOVER_GRACE_MS))
            || within_grace(change.timestamp, anchor.timestamp, TAKEOVER_GRACE_MS);
        let death_candidate =
            state.owner_gone_at.is_some() && fp.captured.elapsed() <= FINGERPRINT_FRESH;
        let pid = self.cached_pid(pid_cache, change.owner);
        // A strike-carrying process asserting slowly while
        // the anchored owner lives: only the text verdict
        // can suppress it, so it earns the read outside the
        // timing windows too. No freshness bound — the
        // anchor is still the last counted assertion.
        let strike_candidate = state.preserver_strikes(pid) >= 1;
        // A slow assertion by a strike-free process while
        // the anchored owner lives earns the read for the
        // acquisition-time proofs: the anchor's exact
        // `TIMESTAMP` value when it served one, and the
        // anchored assertion's exact event millisecond,
        // which needs no `TIMESTAMP` from the anchor. Past
        // a death with no anchored value and a stale
        // fingerprint no read can separate it — a restore
        // of long-dead contents must count — so it earns
        // none there.
        let timestamp_candidate = fp.acquired.is_some() || state.owner_gone_at.is_none();
        if !grace_candidate && !death_candidate && !strike_candidate && !timestamp_candidate {
            return (ContentVerdict::Unknown, false);
        }
        // The anchored window id reused by a different
        // process is a different owner; the same window
        // without positive pid evidence of that is the
        // anchored owner re-copying, whose text needs no
        // verdict.
        if change.owner == fp.owner && !(pid.is_some() && anchor.pid.is_some() && pid != anchor.pid)
        {
            return (ContentVerdict::Unknown, false);
        }
        if pid == Some(state.own_pid)
            || (state.manager_owner.is_some() && pid.is_some() && pid == state.manager_pid)
            || state.is_learned_preserver(pid)
            || self.current_owner(self.clipboard) != Some(change.owner)
        {
            return (ContentVerdict::Unknown, false);
        }
        let pending_before = self.pending.len();
        let text = self.read_text_fingerprint();
        let verdict = match text {
            // An empty text is weak evidence either way: a
            // preserver may have dropped the text format, and
            // empty contents match everything empty.
            Some((_, 0)) | None => ContentVerdict::Unknown,
            Some((hash, len)) if hash == fp.hash && len == fp.len && fp.len > 0 => {
                ContentVerdict::TextMatches
            }
            Some(_) => ContentVerdict::ContentsDiffers,
        };
        // Identical (or unreadable) text can still prove a
        // contents change through the rich formats: added
        // image, or `text/html` bytes differing from the
        // anchor's own. Only the counting direction — a
        // rich subset or byte-identical rich formats leave
        // the text verdict exactly as it was.
        let verdict = if verdict != ContentVerdict::ContentsDiffers
            && fp
                .rich
                .as_ref()
                .is_some_and(|rich| self.candidate_rich_differs(rich))
        {
            ContentVerdict::ContentsDiffers
        } else {
            verdict
        };
        // Identical text plus an acquisition time that
        // proves a preserve — the anchor's exact value, or
        // the anchored assertion's exact event millisecond
        // while its owner still lives — is the
        // preserved-timestamp shape; read the candidate's
        // `TIMESTAMP` only beside identical text, so
        // differing text costs no conversion.
        let preserved_timestamp = verdict == ContentVerdict::TextMatches && {
            let candidate_acquired = self.read_acquisition_timestamp();
            preserved_acquisition(fp.acquired, candidate_acquired, change.timestamp)
                || (state.owner_gone_at.is_none()
                    && preserved_trigger_time(
                        candidate_acquired,
                        anchor.timestamp,
                        change.timestamp,
                    ))
        };
        // Ownership moved while the candidate was answering:
        // the contents read may be a successor's, not its own.
        if self.pending[pending_before..]
            .iter()
            .any(|change| !change.manager_selection)
        {
            return (ContentVerdict::Unknown, false);
        }
        (verdict, preserved_timestamp)
    }

    /// The current owner's `TIMESTAMP` acquisition time,
    /// bounded like the other fingerprint reads. `None`
    /// when the owner refuses it (support is optional in
    /// practice), answers slowly, answers with a type or
    /// size that is not one 32-bit integer, or reports
    /// zero (`CurrentTime`, never a real acquisition) —
    /// all no evidence, never a difference.
    fn read_acquisition_timestamp(&mut self) -> Option<u32> {
        let deadline = Instant::now() + FINGERPRINT_READ_TIMEOUT;
        match self.request_conversion(self.timestamp_atom, deadline) {
            ConvertOutcome::Ready => {}
            ConvertOutcome::Refused | ConvertOutcome::Failed => return None,
        }
        let peek = self
            .conn
            .get_property(false, self.req_win, self.property, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        // ICCCM answers `TIMESTAMP` as `INTEGER`; some
        // owners type it with the target atom itself. An
        // `INCR` answer to a four-byte value is not worth a
        // chunk flow, and retiring the requestor window
        // aborts it cleanly, as for `TARGETS`.
        if peek.type_ == self.incr {
            self.reset_req_win();
            return None;
        }
        if peek.type_ != u32::from(AtomEnum::INTEGER) && peek.type_ != self.timestamp_atom {
            return None;
        }
        let bytes = self.read_fingerprint_property(peek.type_, 4)?;
        let _ = self.conn.delete_property(self.req_win, self.property);
        let _ = self.conn.flush();
        let value = u32::from_ne_bytes(bytes.try_into().ok()?);
        (value != 0).then_some(value)
    }

    /// Rich fingerprint of the current owner: which of
    /// `text/html` / `image/*` it offers, and the hash of
    /// its `text/html` bytes when offered and readable.
    /// `None` when `TARGETS` itself is refused, slow or
    /// malformed — the text fingerprint alone then rules.
    fn capture_rich_fingerprint(&mut self) -> Option<RichFingerprint> {
        let deadline = Instant::now() + FINGERPRINT_READ_TIMEOUT;
        let targets = self.read_targets(deadline)?;
        let offered: Vec<u32> = targets
            .into_iter()
            .filter(|target| *target == self.html_atom || self.image_atoms.contains(target))
            .collect();
        let html = if offered.contains(&self.html_atom) {
            match self.read_format_fingerprint(self.html_atom, false, deadline) {
                FingerprintRead::Text(html) => {
                    Some((fingerprint_hash(html.as_bytes()), html.len()))
                }
                _ => None,
            }
        } else {
            None
        };
        Some(RichFingerprint { offered, html })
    }

    /// Whether the current owner's rich formats prove its
    /// contents differ from the anchored ones (see
    /// [`rich_contents_differ`]). Any unreadable piece is
    /// no evidence, never a difference.
    fn candidate_rich_differs(&mut self, anchor: &RichFingerprint) -> bool {
        let deadline = Instant::now() + FINGERPRINT_READ_TIMEOUT;
        let Some(targets) = self.read_targets(deadline) else {
            return false;
        };
        // Read the candidate's `text/html` only when the
        // comparison can use it: both sides offer it and
        // the anchor's bytes were captured.
        let candidate_html = if targets.contains(&self.html_atom)
            && anchor.offered.contains(&self.html_atom)
            && anchor.html.is_some()
        {
            match self.read_format_fingerprint(self.html_atom, false, deadline) {
                FingerprintRead::Text(html) => {
                    Some((fingerprint_hash(html.as_bytes()), html.len()))
                }
                _ => None,
            }
        } else {
            None
        };
        rich_contents_differ(
            anchor,
            &targets,
            candidate_html,
            self.html_atom,
            &self.image_atoms,
        )
    }

    /// The current owner's `TARGETS` list, bounded: a
    /// well-formed list is a handful of atoms, so an
    /// oversize, `INCR`, wrong-typed or refused answer is
    /// simply no rich evidence.
    fn read_targets(&mut self, deadline: Instant) -> Option<Vec<u32>> {
        match self.request_conversion(self.targets_atom, deadline) {
            ConvertOutcome::Ready => {}
            ConvertOutcome::Refused | ConvertOutcome::Failed => return None,
        }
        let atom_type = u32::from(AtomEnum::ATOM);
        let peek = self
            .conn
            .get_property(false, self.req_win, self.property, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if peek.type_ != atom_type {
            // Includes `INCR`: not worth a chunk flow for a
            // list this small, and retiring the requestor
            // window aborts the transfer cleanly.
            self.reset_req_win();
            return None;
        }
        // At most 256 target atoms; past that the list is
        // not one this comparison can trust to be complete
        // within the bound, so it is no evidence.
        let bytes = self.read_fingerprint_property(atom_type, 256 * 4)?;
        let _ = self.conn.delete_property(self.req_win, self.property);
        let _ = self.conn.flush();
        if bytes.len() % 4 != 0 {
            return None;
        }
        Some(
            bytes
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().expect("4-byte chunk")))
                .collect(),
        )
    }

    /// Hash of the current owner's served text, decoded,
    /// under [`FINGERPRINT_MAX_BYTES`] and
    /// [`FINGERPRINT_READ_TIMEOUT`] in total. `None` for a
    /// non-text, oversize, slow or failed owner — the
    /// caller falls back to the timing rules.
    fn read_text_fingerprint(&mut self) -> Option<(u64, usize)> {
        let deadline = Instant::now() + FINGERPRINT_READ_TIMEOUT;
        for (format, latin1) in self.formats.clone() {
            match self.read_format_fingerprint(format, latin1, deadline) {
                FingerprintRead::Text(text) => {
                    return Some((fingerprint_hash(text.as_bytes()), text.len()));
                }
                FingerprintRead::Refused => continue,
                FingerprintRead::Failed => return None,
            }
        }
        None
    }

    fn read_format_fingerprint(
        &mut self,
        format: u32,
        latin1: bool,
        deadline: Instant,
    ) -> FingerprintRead {
        match self.request_conversion(format, deadline) {
            ConvertOutcome::Ready => match self.read_fingerprint_value(format, latin1, deadline) {
                Some(text) => FingerprintRead::Text(text),
                None => FingerprintRead::Failed,
            },
            ConvertOutcome::Refused => FingerprintRead::Refused,
            ConvertOutcome::Failed => FingerprintRead::Failed,
        }
    }

    /// Ask the current owner to convert the selection to
    /// `target` onto the requestor property and wait for
    /// its answer, queueing XFixes observations meanwhile.
    fn request_conversion(&mut self, target: u32, deadline: Instant) -> ConvertOutcome {
        let _ = self.conn.delete_property(self.req_win, self.property);
        if self
            .conn
            .convert_selection(
                self.req_win,
                self.clipboard,
                target,
                self.property,
                Time::CURRENT_TIME,
            )
            .is_err()
            || self.conn.flush().is_err()
        {
            return ConvertOutcome::Failed;
        }
        loop {
            let Some(event) = self.next_reply_event(deadline) else {
                // A late answer would land on the requestor
                // window and could be mistaken for the next
                // read's; retire the window with it.
                self.reset_req_win();
                return ConvertOutcome::Failed;
            };
            let Event::SelectionNotify(event) = event else {
                continue;
            };
            if event.requestor != self.req_win || event.selection != self.clipboard {
                continue;
            }
            if event.property == u32::from(AtomEnum::NONE) || event.target != target {
                return ConvertOutcome::Refused;
            }
            return ConvertOutcome::Ready;
        }
    }

    /// The owner answered a fingerprint conversion: drain
    /// the property, or the `INCR` chunk flow, under the
    /// cap and deadline.
    fn read_fingerprint_value(
        &mut self,
        format: u32,
        latin1: bool,
        deadline: Instant,
    ) -> Option<String> {
        let peek = self
            .conn
            .get_property(false, self.req_win, self.property, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if peek.type_ == self.incr {
            return self.read_fingerprint_incr(format, latin1, deadline, &peek.value);
        }
        if peek.type_ != format {
            return None;
        }
        let bytes = self.read_fingerprint_property(format, FINGERPRINT_MAX_BYTES)?;
        let _ = self.conn.delete_property(self.req_win, self.property);
        let _ = self.conn.flush();
        decode_fingerprint(bytes, latin1)
    }

    fn read_fingerprint_incr(
        &mut self,
        format: u32,
        latin1: bool,
        deadline: Instant,
        head: &[u8],
    ) -> Option<String> {
        if incr_lower_bound(head).is_some_and(|bound| bound as usize > FINGERPRINT_MAX_BYTES) {
            // Refused from the declared size; destroying the
            // requestor window aborts the transfer.
            self.reset_req_win();
            return None;
        }
        if self
            .conn
            .delete_property(self.req_win, self.property)
            .is_err()
            || self.conn.flush().is_err()
        {
            return None;
        }
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            let event = self.next_reply_event(deadline)?;
            let Event::PropertyNotify(event) = event else {
                continue;
            };
            if event.window != self.req_win
                || event.atom != self.property
                || event.state != Property::NEW_VALUE
            {
                continue;
            }
            let limit = FINGERPRINT_MAX_BYTES.saturating_sub(bytes.len());
            let chunk = match self.read_fingerprint_property(format, limit) {
                Some(chunk) => chunk,
                None => {
                    self.reset_req_win();
                    return None;
                }
            };
            let done = chunk.is_empty();
            bytes.extend_from_slice(&chunk);
            if self
                .conn
                .delete_property(self.req_win, self.property)
                .is_err()
                || self.conn.flush().is_err()
            {
                return None;
            }
            if done {
                return decode_fingerprint(bytes, latin1);
            }
        }
    }

    /// Drain the requestor property, at most `limit` bytes:
    /// a one-unit peek learns the total first, so an
    /// oversize value is refused without draining it.
    fn read_fingerprint_property(&self, format: u32, limit: usize) -> Option<Vec<u8>> {
        let peek = self
            .conn
            .get_property(false, self.req_win, self.property, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if peek.type_ != format {
            return None;
        }
        let total = peek.value.len().saturating_add(peek.bytes_after as usize);
        if total > limit {
            return None;
        }
        let mut bytes: Vec<u8> = Vec::with_capacity(total);
        let mut offset_units: u32 = 0;
        loop {
            let want = CHUNK_BYTES.min(limit.saturating_sub(bytes.len()).saturating_add(1));
            let want_units = (want.div_ceil(4).max(1)) as u32;
            let reply = self
                .conn
                .get_property(
                    false,
                    self.req_win,
                    self.property,
                    format,
                    offset_units,
                    want_units,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.type_ != format || (reply.value.is_empty() && reply.bytes_after > 0) {
                return None;
            }
            bytes.extend_from_slice(&reply.value);
            if bytes.len() > limit {
                return None;
            }
            if reply.bytes_after == 0 {
                return Some(bytes);
            }
            if reply.value.len() % 4 != 0 {
                return None;
            }
            offset_units = offset_units.checked_add((reply.value.len() / 4) as u32)?;
        }
    }

    /// Next conversion reply event before `deadline`,
    /// queueing XFixes observations that arrive meanwhile
    /// for the next drain instead of dropping them.
    fn next_reply_event(&mut self, deadline: Instant) -> Option<Event> {
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            match self.conn.poll_for_event() {
                Ok(Some(Event::XfixesSelectionNotify(event))) => {
                    if let Some(change) = self.observe_event(&event) {
                        self.pending.push(change);
                    }
                }
                Ok(Some(event)) => return Some(event),
                Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                Err(_) => return None,
            }
        }
    }

    /// Destroy and recreate the fingerprint requestor
    /// window: aborts an `INCR` transfer and discards any
    /// late conversion answer addressed to the old window.
    fn reset_req_win(&mut self) {
        let _ = self.conn.destroy_window(self.req_win);
        if let Ok(win) = self.conn.generate_id() {
            if self
                .conn
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    self.root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::COPY_FROM_PARENT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )
                .is_ok()
            {
                self.req_win = win;
            }
        }
        let _ = self.conn.flush();
    }

    /// Fold every queued selection event into `state`.
    /// `Err` = the connection died; events already folded in
    /// stay folded.
    fn drain(&mut self, state: &mut CounterState) -> Result<(), ()> {
        use std::collections::HashMap;
        // Collect first: a fingerprint verdict is only sound
        // for the last CLIPBOARD assertion in the drain (an
        // earlier one's contents have been replaced), which
        // is known only once the queue is read.
        let mut changes: Vec<SelectionChange> = std::mem::take(&mut self.pending);
        let mut collect_failed = false;
        while changes.len() < MAX_COUNTER_EVENTS_PER_DRAIN {
            match self.conn.poll_for_event() {
                Ok(Some(Event::XfixesSelectionNotify(event))) => {
                    if let Some(change) = self.observe_event(&event) {
                        changes.push(change);
                    }
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => {
                    collect_failed = true;
                    break;
                }
            }
        }
        // Per-drain pid cache only: window ids are reused
        // after a client disconnects and the destroy events
        // carry no owner window to invalidate by, so a cache
        // kept across drains could attribute a reused id to
        // the previous client's pid.
        let mut pid_cache: HashMap<u32, Option<u32>> = HashMap::new();
        let mut counted = false;
        for index in 0..changes.len() {
            let mut change = changes[index];
            if !counted
                && !change.manager_selection
                && change.kind == SelectionChangeKind::SetOwner
                && change.owner != 0
                && !changes[index + 1..]
                    .iter()
                    .any(|later| !later.manager_selection)
            {
                (change.content, change.preserved_timestamp) =
                    self.content_verdict(state, &change, &mut pid_cache);
            }
            let mut pid_of = |window: u32| self.cached_pid(&mut pid_cache, window);
            counted |= state.observe(change, !counted, &mut pid_of);
        }
        if collect_failed {
            Err(())
        } else {
            Ok(())
        }
    }
}

/// Outcome of one conversion request to the current
/// owner.
enum ConvertOutcome {
    /// Answered onto the requestor property.
    Ready,
    /// Owner refused this target.
    Refused,
    /// Slow or failed; the requestor window was retired
    /// with any late answer.
    Failed,
}

/// Outcome of asking the current owner for one fingerprint
/// format.
enum FingerprintRead {
    Text(String),
    /// Owner refused this format; try the next.
    Refused,
    /// Slow, oversize, wrong-typed or failed: no
    /// fingerprint, timing rules alone.
    Failed,
}

/// Decode fingerprint bytes as the capped reader does, so
/// the same text served as UTF-8 by one owner and Latin-1
/// by a preserver hashes identically. Invalid UTF-8 in an
/// advertised format is no fingerprint, not empty text.
fn decode_fingerprint(bytes: Vec<u8>, latin1: bool) -> Option<String> {
    if latin1 {
        Some(bytes.into_iter().map(|b| b as char).collect())
    } else {
        String::from_utf8(bytes).ok()
    }
}

/// FNV-1a over the decoded text. Only equality within this
/// process is meaningful, beside the length; an owner
/// crafting a collision can only make its own assertion
/// read as a preserve of contents it already controls.
fn fingerprint_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incr_lower_bound_parses_card32() {
        assert_eq!(incr_lower_bound(&1234u32.to_ne_bytes()), Some(1234));
        assert_eq!(incr_lower_bound(&[]), None);
        assert_eq!(incr_lower_bound(&[1, 2, 3]), None);
    }

    #[test]
    fn decode_capped_bounds_latin1_expansion() {
        // Two Latin-1 'é' bytes are 4 UTF-8 bytes: at the cap
        // they decode, one byte under it they are refused
        // without the expanded String being built.
        let raw = vec![0xe9, 0xe9];
        assert!(matches!(
            decode_capped(raw.clone(), true, 4),
            FormatOutcome::Text(t) if t == "éé"
        ));
        assert!(matches!(
            decode_capped(raw, true, 3),
            FormatOutcome::TooLarge
        ));
        assert_eq!(latin1_utf8_len(b"abc"), 3);
        assert_eq!(latin1_utf8_len(&[0x80, b'a', 0xff]), 5);
    }

    #[test]
    fn decode_capped_utf8_and_invalid() {
        // A leading BOM is payload at this layer (the paste
        // caller strips it); it counts toward the cap as-is.
        assert!(matches!(
            decode_capped("\u{feff}hi".as_bytes().to_vec(), false, 5),
            FormatOutcome::Text(t) if t == "\u{feff}hi"
        ));
        assert!(matches!(
            decode_capped(vec![0xff, 0xfe], false, 8),
            FormatOutcome::Failed
        ));
    }

    #[test]
    fn resolve_format_outcomes_splits_error_from_empty() {
        // Empty / non-text: every format refused promptly.
        assert_eq!(
            resolve_format_outcomes([FormatOutcome::Refused, FormatOutcome::Refused].into_iter()),
            ClipboardTextRead::Text(Some(String::new()))
        );
        // Failed transfer and stalled owner are failed reads,
        // never empty text.
        assert_eq!(
            resolve_format_outcomes([FormatOutcome::Refused, FormatOutcome::Failed].into_iter()),
            ClipboardTextRead::Text(None)
        );
        assert_eq!(
            resolve_format_outcomes([FormatOutcome::TimedOut, FormatOutcome::Refused].into_iter()),
            ClipboardTextRead::Text(None)
        );
        // A later format succeeding wins over an earlier
        // timeout; decisive outcomes stop the iteration.
        assert_eq!(
            resolve_format_outcomes(
                [
                    FormatOutcome::TimedOut,
                    FormatOutcome::Text("hi".to_owned()),
                    FormatOutcome::Failed,
                ]
                .into_iter()
            ),
            ClipboardTextRead::Text(Some("hi".to_owned()))
        );
        assert_eq!(
            resolve_format_outcomes([FormatOutcome::TooLarge].into_iter()),
            ClipboardTextRead::TooLarge
        );
    }

    /// Feed `changes` through a fresh counter state with a
    /// fixed window->pid map, returning the count after
    /// each, exposing the count after every change (a poll
    /// between events, as the dance's baselines do). The
    /// state's own pid is pinned out of the fake pid range.
    fn counter_counts(changes: &[SelectionChange], pids: &[(u32, u32)]) -> Vec<u64> {
        counter_counts_own(changes, pids, u32::MAX, true)
    }

    /// Like [`counter_counts`] but with no exposure between
    /// changes: one idle queue drained at the end, which is
    /// where a slow `CLIPBOARD_MANAGER` claim can still
    /// un-count its takeover.
    fn counter_counts_one_drain(changes: &[SelectionChange], pids: &[(u32, u32)]) -> Vec<u64> {
        counter_counts_own(changes, pids, u32::MAX, false)
    }

    fn counter_counts_own(
        changes: &[SelectionChange],
        pids: &[(u32, u32)],
        own_pid: u32,
        expose_each: bool,
    ) -> Vec<u64> {
        let mut state = CounterState {
            own_pid,
            ..CounterState::default()
        };
        let mut counts = Vec::new();
        for &change in changes {
            let mut pid_of = |window: u32| {
                pids.iter()
                    .find(|&&(w, _)| w == window)
                    .map(|&(_, pid)| pid)
            };
            state.observe(change, true, &mut pid_of);
            counts.push(state.count);
            if expose_each {
                state.expose();
            }
        }
        counts
    }

    fn clip(owner: u32, timestamp: u32) -> SelectionChange {
        SelectionChange {
            manager_selection: false,
            kind: SelectionChangeKind::SetOwner,
            owner,
            timestamp,
            content: ContentVerdict::Unknown,
            preserved_timestamp: false,
        }
    }
    fn clip_gone(timestamp: u32) -> SelectionChange {
        SelectionChange {
            manager_selection: false,
            kind: SelectionChangeKind::OwnerGone,
            owner: 0,
            timestamp,
            content: ContentVerdict::Unknown,
            preserved_timestamp: false,
        }
    }
    fn manager(owner: u32, timestamp: u32) -> SelectionChange {
        SelectionChange {
            manager_selection: true,
            kind: SelectionChangeKind::SetOwner,
            owner,
            timestamp,
            content: ContentVerdict::Unknown,
            preserved_timestamp: false,
        }
    }
    fn clip_content(owner: u32, timestamp: u32, content: ContentVerdict) -> SelectionChange {
        SelectionChange {
            content,
            ..clip(owner, timestamp)
        }
    }
    fn clip_preserved(owner: u32, timestamp: u32) -> SelectionChange {
        SelectionChange {
            content: ContentVerdict::TextMatches,
            preserved_timestamp: true,
            ..clip(owner, timestamp)
        }
    }
    fn manager_gone(timestamp: u32) -> SelectionChange {
        SelectionChange {
            manager_selection: true,
            kind: SelectionChangeKind::OwnerGone,
            owner: 0,
            timestamp,
            content: ContentVerdict::Unknown,
            preserved_timestamp: false,
        }
    }

    #[test]
    fn counter_counts_copies_and_same_owner_recopy() {
        // No manager: every assertion counts, including the
        // same window re-asserting (the same-text re-copy an
        // owner-id fingerprint cannot see) and a clear.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip(10, 10_000),
                    clip(20, 20_000),
                    clip(0, 30_000)
                ],
                &[]
            ),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn counter_suppresses_manager_takeover_same_window() {
        // Manager claims CLIPBOARD_MANAGER, app copies, app
        // exits, manager preserves by asserting CLIPBOARD
        // itself: only the app copy counts.
        assert_eq!(
            counter_counts(
                &[
                    manager(50, 0),
                    clip(10, 10_000),
                    clip_gone(20_000),
                    clip(50, 30_000)
                ],
                &[(50, 500), (10, 100)]
            ),
            vec![0, 1, 1, 1]
        );
    }

    #[test]
    fn counter_suppresses_manager_takeover_other_window_same_pid() {
        // The manager serves CLIPBOARD from a different window
        // of its process than the one claiming
        // CLIPBOARD_MANAGER: pid identity suppresses it, while
        // another process's copy still counts.
        assert_eq!(
            counter_counts(
                &[
                    manager(50, 0),
                    clip(10, 10_000),
                    clip(51, 20_000),
                    clip(20, 30_000)
                ],
                &[(50, 500), (51, 500), (10, 100), (20, 200)]
            ),
            vec![0, 1, 1, 2]
        );
    }

    #[test]
    fn counter_copy_then_immediate_takeover_still_counts() {
        // An immediate-takeover manager asserts right after
        // each copy: the copy assertion precedes the takeover
        // in the stream, so the pair still moves the count —
        // including a same-text re-copy by the same app.
        assert_eq!(
            counter_counts(
                &[
                    manager(50, 0),
                    clip(10, 10_000),
                    clip(51, 20_000),
                    clip(10, 30_000),
                    clip(51, 40_000)
                ],
                &[(50, 500), (51, 500), (10, 100)]
            ),
            vec![0, 1, 1, 2, 2]
        );
    }

    #[test]
    fn counter_manager_release_and_reclaim() {
        // After the manager dies its old window asserting
        // CLIPBOARD is an ordinary copy again; a new manager
        // is then suppressed by its own identity.
        assert_eq!(
            counter_counts(
                &[
                    manager(50, 0),
                    manager_gone(10_000),
                    clip(51, 20_000),
                    manager(60, 30_000),
                    clip(61, 40_000),
                    clip(0, 50_000),
                ],
                &[(50, 500), (51, 500), (60, 600), (61, 600)]
            ),
            vec![0, 0, 1, 1, 1, 2]
        );
    }

    #[test]
    fn counter_owner_death_without_manager_does_not_count() {
        // Pinned: counting the destroy would false-positive
        // the manager-preserve sequence; the empty clipboard
        // is the text channel's evidence, not the counter's.
        assert_eq!(
            counter_counts(&[clip(10, 0), clip_gone(10_000)], &[]),
            vec![1, 1]
        );
    }

    #[test]
    fn counter_unknown_pid_is_suppressed_not_counted() {
        // With a manager present, an assertion whose pid
        // cannot be resolved (owner already exited, remote
        // client) cannot be told from the manager's other
        // window: suppressed, never counted — a missed
        // same-text copy is the old text-only behaviour, a
        // counted takeover would skip the dance's
        // paste/restore. Same when the manager's own pid is
        // unresolvable.
        assert_eq!(
            counter_counts(&[manager(50, 0), clip(99, 10_000)], &[(50, 500)]),
            vec![0, 0]
        );
        assert_eq!(
            counter_counts(&[manager(50, 0), clip(10, 10_000)], &[(10, 100)]),
            vec![0, 0]
        );
        // And a copy from the manager process itself (history
        // pick) is suppressed — the pinned false-negative the
        // text channel covers when the text differs.
        assert_eq!(
            counter_counts(&[manager(50, 0), clip(52, 10_000)], &[(50, 500), (52, 500)]),
            vec![0, 0]
        );
    }

    #[test]
    fn counter_suppresses_unclaimed_preserve_after_owner_death() {
        // A persistence daemon that never claims
        // CLIPBOARD_MANAGER re-owns the contents right after
        // the owner exits: suppressed by the death-anchored
        // grace window, including a second preserving
        // assertion inside the same window. A later copy
        // still counts.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip(70, 10_100),
                    clip(71, 10_400),
                    clip(20, 11_000),
                ],
                &[(10, 100), (70, 700), (71, 700), (20, 200)]
            ),
            vec![1, 1, 1, 1, 2]
        );
        // Boundary: at the grace bound suppressed, past it
        // counted when no fingerprint vouches for the text
        // — the slow preserver residual, pinned.
        assert_eq!(
            counter_counts(
                &[clip(10, 0), clip_gone(10_000), clip(70, 10_500)],
                &[(10, 100), (70, 700)]
            ),
            vec![1, 1, 1]
        );
        assert_eq!(
            counter_counts(
                &[clip(10, 0), clip_gone(10_000), clip(70, 10_501)],
                &[(10, 100), (70, 700)]
            ),
            vec![1, 1, 2]
        );
    }

    #[test]
    fn counter_suppresses_unclaimed_immediate_takeover() {
        // A sync daemon re-owns the contents right after
        // each counted assertion — the dance's own write
        // included, since the anchor is the counted
        // assertion, whoever made it. The same owner
        // re-copying inside the window still counts (the
        // same-text signal), as does a copy after it.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip(70, 100),
                    clip(10, 200),
                    clip(70, 300),
                    clip(20, 10_000),
                ],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 1, 2, 2, 3]
        );
        // Takeover of the cleared state is suppressed too:
        // the clear is a counted assertion with no owner.
        assert_eq!(
            counter_counts(&[clip(0, 0), clip(70, 100)], &[(70, 700)]),
            vec![1, 1]
        );
        // Boundary past the grace window counts.
        assert_eq!(
            counter_counts(&[clip(10, 0), clip(70, 501)], &[(10, 100), (70, 700)]),
            vec![1, 2]
        );
    }

    #[test]
    fn counter_grace_exemptions_keep_genuine_copies() {
        // Another window of the counted assertion's process
        // inside the grace window is that process copying
        // again, not a daemon preserving its contents.
        assert_eq!(
            counter_counts(&[clip(10, 0), clip(11, 100)], &[(10, 100), (11, 100)]),
            vec![1, 2]
        );
        // This process's own assertion inside the window
        // counts and re-anchors the window, so the daemon
        // re-owning the dance's write after it is still
        // suppressed.
        assert_eq!(
            counter_counts_own(
                &[clip(10, 0), clip(12, 100), clip(70, 400), clip(20, 10_000)],
                &[(10, 100), (12, 900), (70, 700), (20, 200)],
                900,
                true,
            ),
            vec![1, 2, 2, 3]
        );
        // Manager identity outranks the own-process
        // exemption: when this process is the manager its
        // preserving assertion is suppressed, while beside
        // another manager its assertion counts as before.
        assert_eq!(
            counter_counts_own(
                &[manager(50, 0), clip(51, 10_000)],
                &[(50, 900), (51, 900)],
                900,
                true,
            ),
            vec![0, 0]
        );
        assert_eq!(
            counter_counts_own(
                &[manager(50, 0), clip(12, 10_000)],
                &[(50, 500), (12, 900)],
                900,
                true,
            ),
            vec![0, 1]
        );
        // Pinned false negative: a genuine different-owner
        // copy inside the grace window is suppressed like a
        // takeover (only same-text matters; differing text
        // is the text channel's evidence). The window is
        // anchored on the counted assertion and does not
        // chain through the suppressed one, so the same
        // owner copying again past the bound counts.
        assert_eq!(
            counter_counts(
                &[clip(10, 0), clip(20, 100), clip(20, 600)],
                &[(10, 100), (20, 200)]
            ),
            vec![1, 1, 2]
        );
    }

    #[test]
    fn counter_learns_preserver_after_repeated_takeovers() {
        // Three grace-suppressed takeovers learn the daemon
        // process; its slow re-assertion afterwards is
        // suppressed outside the grace window, while another
        // process's copy still counts.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip(70, 100),
                    clip(10, 10_000),
                    clip(70, 10_100),
                    clip(10, 20_000),
                    clip(70, 20_100),
                    clip(70, 30_000),
                    clip(20, 40_000),
                ],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 1, 2, 2, 3, 3, 3, 4]
        );
    }

    #[test]
    fn counter_slow_claim_uncounts_takeover_before_exposure() {
        // The manager takes over before claiming
        // CLIPBOARD_MANAGER, and both events sit in one idle
        // queue: the claim un-counts the takeover, restoring
        // the exposed value, and later assertions by the
        // manager stay suppressed by identity.
        assert_eq!(
            counter_counts_one_drain(
                &[clip(70, 0), manager(71, 60_000), clip(71, 61_000)],
                &[(70, 700), (71, 700)]
            ),
            vec![1, 0, 0]
        );
        // Once the count was exposed with the takeover
        // included, the claim must not un-count it:
        // baselines taken since would break.
        assert_eq!(
            counter_counts(&[clip(70, 0), manager(71, 60_000)], &[(70, 700), (71, 700)]),
            vec![1, 1]
        );
        // A claim by a different process, or after another
        // counted assertion, un-counts nothing.
        assert_eq!(
            counter_counts_one_drain(&[clip(10, 0), manager(50, 10_000)], &[(10, 100), (50, 500)]),
            vec![1, 1]
        );
        assert_eq!(
            counter_counts_one_drain(
                &[clip(70, 0), clip(10, 10_000), manager(71, 20_000)],
                &[(70, 700), (10, 100), (71, 700)]
            ),
            vec![1, 2, 2]
        );
    }

    #[test]
    fn counter_grace_window_wraps_server_time() {
        // Server timestamps wrap: a takeover just after the
        // wrap is still inside the grace window of a counted
        // assertion just before it.
        assert_eq!(
            counter_counts(
                &[clip(10, u32::MAX - 100), clip(70, 200), clip(20, 1_000)],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 1, 2]
        );
    }

    #[test]
    fn counter_unclaimed_takeover_beside_claiming_manager() {
        // A second, non-claiming daemon beside a claiming
        // manager: its assertion is positively not the
        // manager's pid, but the takeover timing still
        // suppresses it.
        assert_eq!(
            counter_counts(
                &[manager(50, 0), clip(10, 10_000), clip(70, 10_100)],
                &[(50, 500), (10, 100), (70, 700)]
            ),
            vec![0, 1, 1]
        );
    }

    #[test]
    fn counter_grace_different_text_counts() {
        // A different owner asserting different text inside
        // the grace window is not preserving the anchored
        // contents: it counts, earns no preserver strike
        // (the same process doing it again counts again,
        // never learned), and anchors the window itself, so
        // a preserving takeover of the new contents right
        // after it is still suppressed.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_content(20, 100, ContentVerdict::ContentsDiffers),
                    clip(70, 200),
                    clip_content(20, 10_000, ContentVerdict::ContentsDiffers),
                    clip_content(20, 20_000, ContentVerdict::ContentsDiffers),
                    clip_content(20, 30_000, ContentVerdict::ContentsDiffers),
                ],
                &[(10, 100), (20, 200), (70, 700)]
            ),
            vec![1, 2, 2, 3, 4, 5]
        );
        // Identical text inside the window stays suppressed
        // like a takeover — the same-text false negative no
        // signal separates from a preserve.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_content(20, 100, ContentVerdict::TextMatches)
                ],
                &[(10, 100), (20, 200)]
            ),
            vec![1, 1]
        );
        // Different text after an owner death inside the
        // window counts too: the contents changed, they
        // were not preserved.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip_content(20, 10_100, ContentVerdict::ContentsDiffers)
                ],
                &[(10, 100), (20, 200)]
            ),
            vec![1, 1, 2]
        );
    }

    #[test]
    fn counter_slow_death_preserve_with_matching_text_suppressed() {
        // The anchored owner dies and a preserver re-owns
        // identical text well past the grace window: with a
        // fingerprint verdict it is suppressed and earns a
        // strike, so three such preserves learn the process
        // and its later slow assertion is suppressed even
        // with no death anchor. Another process still counts.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip_content(70, 60_000, ContentVerdict::TextMatches),
                    clip(10, 100_000),
                    clip_gone(110_000),
                    clip_content(70, 160_000, ContentVerdict::TextMatches),
                    clip(10, 200_000),
                    clip_gone(210_000),
                    clip_content(70, 260_000, ContentVerdict::TextMatches),
                    clip(70, 300_000),
                    clip(20, 310_000),
                ],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 1, 1, 2, 2, 2, 3, 3, 3, 3, 4]
        );
        // Different text after the death, however slow, is
        // a copy; unknown text keeps the old timing rule.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip_content(20, 60_000, ContentVerdict::ContentsDiffers)
                ],
                &[(10, 100), (20, 200)]
            ),
            vec![1, 1, 2]
        );
        // Identical text with no death — a slow immediate
        // takeover while the copied owner is still alive —
        // counts: in principle indistinguishable from the
        // genuine same-text re-copy, pinned.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_content(70, 60_000, ContentVerdict::TextMatches)
                ],
                &[(10, 100), (70, 700)]
            ),
            vec![1, 2]
        );
        // A counted assertion after the death clears the
        // death anchor: a later identical-text assertion
        // is the alive-owner shape again and counts.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip(20, 60_000),
                    clip_content(70, 120_000, ContentVerdict::TextMatches)
                ],
                &[(10, 100), (20, 200), (70, 700)]
            ),
            vec![1, 1, 2, 3]
        );
        // Exemptions: another window of the dead owner's
        // process re-copying identical text counts, as does
        // this process's own assertion (the dance restore).
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip_content(11, 60_000, ContentVerdict::TextMatches)
                ],
                &[(10, 100), (11, 100)]
            ),
            vec![1, 1, 2]
        );
        assert_eq!(
            counter_counts_own(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip_content(12, 60_000, ContentVerdict::TextMatches)
                ],
                &[(10, 100), (12, 900)],
                900,
                true,
            ),
            vec![1, 1, 2]
        );
        // The dead owner's window id reused by a different
        // process is still the preserve; the same window
        // and process re-asserting identical text is the
        // same-text re-copy and counts. The pid map is
        // per-change in reality (the watcher resolves it at
        // drain time), so the reused id maps to the new
        // process here and the anchor's pid is the one
        // recorded when it was counted.
        let mut state = CounterState {
            own_pid: u32::MAX,
            ..CounterState::default()
        };
        let mut pid_of = |_: u32| Some(100);
        state.observe(clip(10, 0), true, &mut pid_of);
        state.observe(clip_gone(10_000), true, &mut pid_of);
        // Same window id, now owned by another process.
        let mut pid_of = |_: u32| Some(700);
        state.observe(
            clip_content(10, 60_000, ContentVerdict::TextMatches),
            true,
            &mut pid_of,
        );
        assert_eq!(state.count, 1);
    }

    #[test]
    fn counter_slow_identical_takeover_by_strike_pid_suppressed() {
        // One grace-suppressed takeover earns the daemon a
        // strike; its slow identical-text takeover while
        // the anchored owner is still alive is then
        // suppressed by pattern history plus identical
        // text, earning further strikes until learned,
        // after which even a text-blind slow assertion is
        // suppressed. Another process still counts.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip(70, 100),
                    clip_content(70, 60_000, ContentVerdict::TextMatches),
                    clip_content(70, 120_000, ContentVerdict::TextMatches),
                    clip(70, 180_000),
                    clip(20, 240_000),
                ],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 1, 1, 1, 1, 2]
        );
        // A strike earned by a death preserve counts the
        // same: the next anchor's slow identical-text
        // takeover by that process is suppressed while the
        // new owner lives.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_gone(10_000),
                    clip_content(70, 60_000, ContentVerdict::TextMatches),
                    clip(20, 100_000),
                    clip_content(70, 160_000, ContentVerdict::TextMatches),
                ],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 1, 1, 2, 2]
        );
        // The strike alone does not suppress: slow
        // different text from the strike-carrying process
        // counts and anchors itself, and that process then
        // re-copying its own anchored text — another window
        // of it, identical text — counts too, as does the
        // anchored window itself re-asserting.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip(70, 100),
                    clip_content(70, 60_000, ContentVerdict::ContentsDiffers),
                    clip_content(71, 120_000, ContentVerdict::TextMatches),
                    clip_content(71, 180_000, ContentVerdict::TextMatches),
                ],
                &[(10, 100), (70, 700), (71, 700)]
            ),
            vec![1, 1, 2, 3, 4]
        );
        // Slow identical text with unknown verdict from a
        // strike-carrying process still counts: the strike
        // is one signal, not suppression by itself, until
        // learned at three.
        assert_eq!(
            counter_counts(
                &[clip(10, 0), clip(70, 100), clip(70, 60_000)],
                &[(10, 100), (70, 700)]
            ),
            vec![1, 1, 2]
        );
    }

    #[test]
    fn preserved_acquisition_only_on_exact_value() {
        // Identical acquisition value, strictly later
        // assertion: the preserved shape, including across
        // the wrapping clock.
        assert!(preserved_acquisition(Some(10_000), Some(10_000), 70_000));
        assert!(preserved_acquisition(
            Some(u32::MAX - 10),
            Some(u32::MAX - 10),
            5_000
        ));
        // Same millisecond: a copy in the anchor's own
        // millisecond reports it naturally.
        assert!(!preserved_acquisition(Some(10_000), Some(10_000), 10_000));
        // Differing value: a fresh takeover time and a
        // genuine copy are the same shape.
        assert!(!preserved_acquisition(Some(10_000), Some(70_000), 70_000));
        // Either side refusing `TIMESTAMP`, and zero
        // (`CurrentTime`), are no evidence.
        assert!(!preserved_acquisition(None, Some(10_000), 70_000));
        assert!(!preserved_acquisition(Some(10_000), None, 70_000));
        assert!(!preserved_acquisition(Some(0), Some(0), 70_000));
        // Assertion before the acquisition, and exactly
        // half the wrapping range after it, are ambiguous
        // in wrapping server time.
        assert!(!preserved_acquisition(Some(10_000), Some(10_000), 5_000));
        assert!(!preserved_acquisition(
            Some(10_000),
            Some(10_000),
            10_000u32.wrapping_add(0x8000_0000)
        ));
    }

    #[test]
    fn preserved_trigger_time_only_on_exact_anchor_event() {
        // The anchored assertion's exact event millisecond,
        // asserted past the grace window: the preserver
        // reacting to that event, including across the
        // wrapping clock.
        assert!(preserved_trigger_time(Some(10_000), 10_000, 70_000));
        assert!(preserved_trigger_time(
            Some(u32::MAX - 10),
            u32::MAX - 10,
            5_000
        ));
        // Inside the grace window the timing rule already
        // suppresses; this proof is not claimed there,
        // where a genuine copy triggered in the anchor's
        // millisecond and asserted promptly is the same
        // shape.
        assert!(!preserved_trigger_time(Some(10_000), 10_000, 10_000));
        assert!(!preserved_trigger_time(
            Some(10_000),
            10_000,
            10_000 + TAKEOVER_GRACE_MS
        ));
        assert!(preserved_trigger_time(
            Some(10_000),
            10_000,
            10_001 + TAKEOVER_GRACE_MS
        ));
        // Neighbouring values are no evidence: a genuine
        // copy triggered a millisecond either side of the
        // anchor and asserted late, and a preserver
        // stamping its fetch start, are the same shape and
        // count.
        assert!(!preserved_trigger_time(Some(9_999), 10_000, 70_000));
        assert!(!preserved_trigger_time(Some(10_001), 10_000, 70_000));
        // A fresh value at the assertion is the copy shape
        // verbatim; absent, zero, old and future values are
        // a broken `TIMESTAMP` owner, not a preserve.
        assert!(!preserved_trigger_time(Some(70_000), 10_000, 70_000));
        assert!(!preserved_trigger_time(None, 10_000, 70_000));
        assert!(!preserved_trigger_time(Some(0), 0, 70_000));
        assert!(!preserved_trigger_time(Some(1_000), 10_000, 70_000));
        assert!(!preserved_trigger_time(Some(80_000), 10_000, 70_000));
    }

    #[test]
    fn counter_manager_takeover_earns_strike_for_after_release() {
        // A manager takeover is suppressed by identity and
        // earns its process a preserver strike: after it
        // releases `CLIPBOARD_MANAGER`, its slow
        // identical-text re-assertion while the anchored
        // owner lives is suppressed by pattern history
        // instead of counting as a fresh copy, while
        // differing text from it still counts below the
        // learned threshold. Both serving shapes earn the
        // strike: another window of the manager process,
        // and the claiming window itself.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    manager(80, 1_000),
                    clip(81, 2_000),
                    manager_gone(3_000),
                    clip_content(81, 60_000, ContentVerdict::TextMatches),
                    clip_content(81, 120_000, ContentVerdict::ContentsDiffers),
                ],
                &[(10, 100), (80, 800), (81, 800)]
            ),
            vec![1, 1, 1, 1, 1, 2]
        );
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    manager(80, 1_000),
                    clip(80, 2_000),
                    manager_gone(3_000),
                    clip_content(80, 60_000, ContentVerdict::TextMatches),
                    clip(20, 120_000),
                ],
                &[(10, 100), (80, 800), (20, 200)]
            ),
            vec![1, 1, 1, 1, 1, 2]
        );
        // A manager that never took over earns no strike:
        // after its release its slow identical-text
        // assertion is an ordinary same-text copy again.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    manager(80, 1_000),
                    manager_gone(2_000),
                    clip_content(81, 60_000, ContentVerdict::TextMatches),
                ],
                &[(10, 100), (80, 800), (81, 800)]
            ),
            vec![1, 1, 1, 2]
        );
    }

    #[test]
    fn counter_suppresses_slow_takeover_preserving_timestamp() {
        // Strike-free, slow, anchored owner alive: identical
        // text alone counts (the genuine same-text re-copy,
        // pinned), but identical text reporting the anchor's
        // exact acquisition time is a preserve and is
        // suppressed, earning the strike that then suppresses
        // its next slow identical-text assertion too. Another
        // process still counts.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_content(70, 60_000, ContentVerdict::TextMatches),
                    clip(10, 120_000),
                    clip_preserved(70, 180_000),
                    clip_content(70, 240_000, ContentVerdict::TextMatches),
                    clip(20, 300_000),
                ],
                &[(10, 100), (70, 700), (20, 200)]
            ),
            vec![1, 2, 3, 3, 3, 4]
        );
        // The anchored process re-copying its own text is
        // exempt even in the preserved shape — another
        // window of it, and the anchored window itself —
        // and differing text counts whatever acquisition
        // time was reported (the watcher only sets the flag
        // beside identical text; the classification does
        // not trust it alone).
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_preserved(11, 60_000),
                    clip_preserved(11, 120_000),
                    SelectionChange {
                        content: ContentVerdict::ContentsDiffers,
                        preserved_timestamp: true,
                        ..clip(70, 180_000)
                    },
                ],
                &[(10, 100), (11, 100), (70, 700)]
            ),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn rich_contents_differ_only_on_proof() {
        // Fake atoms: html, two images, text spellings and
        // the synthesisable additions.
        let (html, png, jpeg, utf8, uri_list) = (1, 2, 3, 4, 5);
        let images = [png, jpeg];
        let anchor = RichFingerprint {
            offered: vec![html],
            html: Some((42, 10)),
        };
        let differs = |candidate: &[u32], candidate_html| {
            rich_contents_differ(&anchor, candidate, candidate_html, html, &images)
        };
        // Byte-identical html, a rich subset (html dropped,
        // as a text-only preserver or a plain-text copy
        // serves), and added text spellings / uri-list
        // (synthesisable from plain text) prove nothing.
        assert!(!differs(&[html, utf8], Some((42, 10))));
        // The full list identical, and the same formats in
        // another order, prove nothing either: a preserver
        // serves the fetched list in fetched order and a
        // genuine copy from the same toolkit serves the
        // same list in the same order.
        assert!(!differs(&[html], Some((42, 10))));
        assert!(!differs(&[utf8, html], Some((42, 10))));
        assert!(!differs(&[utf8], None));
        assert!(!differs(&[html, utf8, uri_list], Some((42, 10))));
        // Differing html bytes, and an image the anchor
        // never offered, prove the contents changed.
        assert!(differs(&[html, utf8], Some((43, 10))));
        assert!(differs(&[html, utf8], Some((42, 11))));
        assert!(differs(&[utf8, png], None));
        // Unreadable candidate html is no evidence.
        assert!(!differs(&[html, utf8], None));
        // Anchor offered no html: candidate html alone is
        // synthesisable from the text, so it proves
        // nothing; an added image still does. An image the
        // anchor itself offered proves nothing either.
        let text_only = RichFingerprint {
            offered: vec![],
            html: None,
        };
        assert!(!rich_contents_differ(
            &text_only,
            &[utf8, html],
            Some((42, 10)),
            html,
            &images
        ));
        assert!(rich_contents_differ(
            &text_only,
            &[utf8, png],
            None,
            html,
            &images
        ));
        let image_anchor = RichFingerprint {
            offered: vec![png],
            html: None,
        };
        assert!(!rich_contents_differ(
            &image_anchor,
            &[utf8, png],
            None,
            html,
            &images
        ));
        assert!(rich_contents_differ(
            &image_anchor,
            &[utf8, png, jpeg],
            None,
            html,
            &images
        ));
        // The verdict this feeds counts in every shape the
        // text verdict does — grace, after the death, and
        // from a strike-carrying process — where identical
        // text alone was suppressed (pinned above). The
        // shape no rich signal separates stays suppressed:
        // identical text with a rich subset after the
        // death, which is TextMatches here.
        assert_eq!(
            counter_counts(
                &[
                    clip(10, 0),
                    clip_content(70, 100, ContentVerdict::ContentsDiffers),
                    clip(10, 10_000),
                    clip_gone(20_000),
                    clip_content(70, 80_000, ContentVerdict::ContentsDiffers),
                    clip(10, 100_000),
                    clip_content(70, 100_100, ContentVerdict::TextMatches),
                    clip_content(70, 160_000, ContentVerdict::ContentsDiffers),
                ],
                &[(10, 100), (70, 700)]
            ),
            vec![1, 2, 3, 3, 4, 5, 5, 6]
        );
    }

    /// Real X11 round-trip for the change counter — run alone
    /// under a virtual display (it asserts CLIPBOARD /
    /// CLIPBOARD_MANAGER ownership):
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux_x11_clipboard::tests::x11_clipboard_counter_round_trip`
    ///
    /// Every fake owner here is this same process, so the
    /// manager's pid is also the app's pid: the sequence
    /// therefore claims the manager only after the genuine
    /// copies, and the takeover assertion is suppressed by
    /// pid despite using a different window — the multi-window
    /// manager shape. Distinct-process copies are covered by
    /// the pure classification tests above.
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn x11_clipboard_counter_round_trip() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let mk = || {
            let (conn, screen) = x11rb::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            let win = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::COPY_FROM_PARENT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap();
            conn.flush().unwrap();
            (conn, win)
        };
        let intern = |conn: &RustConnection, name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let mut counter = ClipboardChangeCounter::new();
        let baseline = counter
            .counter()
            .expect("Xvfb provides XFixes + XRes, counter must be offered");
        // No assertion since the baseline: stable.
        assert_eq!(counter.counter(), Some(baseline));

        let (app, app_win) = mk();
        let clipboard = intern(&app, "CLIPBOARD");
        let manager_selection = intern(&app, "CLIPBOARD_MANAGER");
        let assert_owner = |conn: &RustConnection, win: u32, selection: u32| {
            conn.set_selection_owner(win, selection, Time::CURRENT_TIME)
                .unwrap();
            conn.flush().unwrap();
            // Sync round-trip: the assertion (and the XFixes
            // event queued for the watcher) is visible before
            // the counter poll, like the helper's `ready`.
            assert_eq!(
                conn.get_selection_owner(selection)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .owner,
                win
            );
        };
        // First copy, then a same-owner re-copy: both move it.
        assert_owner(&app, app_win, clipboard);
        let after_copy = counter.counter().unwrap();
        assert_ne!(after_copy, baseline);
        assert_owner(&app, app_win, clipboard);
        let after_recopy = counter.counter().unwrap();
        assert_ne!(after_recopy, after_copy);
        // Clear counts; owner death does not.
        assert_owner(&app, u32::from(AtomEnum::NONE), clipboard);
        let after_clear = counter.counter().unwrap();
        assert_ne!(after_clear, after_recopy);
        assert_owner(&app, app_win, clipboard);
        let after_copy2 = counter.counter().unwrap();
        assert_ne!(after_copy2, after_clear);
        app.destroy_window(app_win).unwrap();
        app.flush().unwrap();
        let _ = app.get_selection_owner(clipboard).unwrap().reply().unwrap();
        assert_eq!(counter.counter(), Some(after_copy2));
        // Manager claims CLIPBOARD_MANAGER from one window and
        // preserves the contents from another window of the
        // same process: suppressed.
        let (mgr, mgr_win) = mk();
        let mgr_clip_win = mgr.generate_id().unwrap();
        let root = mgr.setup().roots[0].root;
        mgr.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            mgr_clip_win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
        mgr.flush().unwrap();
        assert_owner(&mgr, mgr_win, manager_selection);
        assert_eq!(counter.counter(), Some(after_copy2));
        assert_owner(&mgr, mgr_clip_win, clipboard);
        assert_eq!(counter.counter(), Some(after_copy2));
        // The pid the suppression relied on is this process's.
        let watcher = counter.watcher.as_ref().unwrap();
        assert_eq!(watcher.pid_of(mgr_clip_win), Some(std::process::id()));
        // TIMESTAMP is refused by an arboard owner — the
        // empirical half of why timestamp polling cannot
        // re-baseline after this process's own write.
        let mut clip = arboard::Clipboard::new().unwrap();
        clip.set_text("counter-probe".to_owned()).unwrap();
        let (req, req_win) = mk();
        let timestamp = intern(&req, "TIMESTAMP");
        let property = intern(&req, "OPENRECORDER_COUNTER_PROBE");
        req.convert_selection(req_win, clipboard, timestamp, property, Time::CURRENT_TIME)
            .unwrap();
        req.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut refused = false;
        while Instant::now() < deadline {
            match req.poll_for_event() {
                Ok(Some(Event::SelectionNotify(event))) => {
                    refused = event.property == u32::from(AtomEnum::NONE);
                    break;
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                Err(_) => break,
            }
        }
        assert!(refused, "arboard owner must refuse TIMESTAMP");
    }

    /// A non-claiming preserver in a real second process —
    /// run alone under a virtual display:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux_x11_clipboard::tests::x11_clipboard_counter_unclaimed_preserver`
    ///
    /// The forked child asserts `CLIPBOARD` without ever
    /// claiming `CLIPBOARD_MANAGER`, first inside the grace
    /// window after this process's assertion and after the
    /// owner death (both suppressed), then slowly after a
    /// death (counted: the pinned residual). A pipe tells
    /// the parent the child's assertion is on the server
    /// before the counter poll, like the helper's `ready`.
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn x11_clipboard_counter_unclaimed_preserver() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        // Fork a preserver child that asserts CLIPBOARD and
        // holds it until killed; returns its pid once the
        // assertion is visible on the server.
        fn spawn_preserver() -> i32 {
            let mut fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                // Child: only X11 calls, a pipe write, sleep,
                // and _exit — never back into the test harness.
                unsafe { libc::close(fds[0]) };
                let (conn, screen) = x11rb::connect(None).unwrap();
                let root = conn.setup().roots[screen].root;
                let clipboard = conn
                    .intern_atom(false, b"CLIPBOARD")
                    .unwrap()
                    .reply()
                    .unwrap()
                    .atom;
                let win = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::COPY_FROM_PARENT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                conn.set_selection_owner(win, clipboard, Time::CURRENT_TIME)
                    .unwrap();
                conn.flush().unwrap();
                assert_eq!(
                    conn.get_selection_owner(clipboard)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .owner,
                    win
                );
                let byte = [1u8; 1];
                unsafe {
                    libc::write(fds[1], byte.as_ptr().cast(), 1);
                    libc::sleep(30);
                    libc::_exit(0);
                }
            }
            unsafe { libc::close(fds[1]) };
            let mut byte = [0u8; 1];
            let read = unsafe { libc::read(fds[0], byte.as_mut_ptr().cast(), 1) };
            unsafe { libc::close(fds[0]) };
            assert_eq!(read, 1, "preserver child did not assert");
            pid
        }
        fn kill_preserver(pid: i32) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
        }

        let mut counter = ClipboardChangeCounter::new();
        let baseline = counter
            .counter()
            .expect("Xvfb provides XFixes + XRes, counter must be offered");
        // This process copies: counted.
        let (app, screen) = x11rb::connect(None).unwrap();
        let root = app.setup().roots[screen].root;
        let clipboard = app
            .intern_atom(false, b"CLIPBOARD")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let app_win = app.generate_id().unwrap();
        app.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            app_win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
        let assert_app = |app: &RustConnection| {
            app.set_selection_owner(app_win, clipboard, Time::CURRENT_TIME)
                .unwrap();
            app.flush().unwrap();
            assert_eq!(
                app.get_selection_owner(clipboard)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .owner,
                app_win
            );
        };
        assert_app(&app);
        let after_copy = counter.counter().unwrap();
        assert_ne!(after_copy, baseline);
        // Immediate takeover by the unclaimed preserver,
        // inside the grace window: suppressed.
        let preserver = spawn_preserver();
        assert_eq!(counter.counter(), Some(after_copy));
        kill_preserver(preserver);
        // Owner death, then the preserver re-owns inside the
        // grace window: suppressed. (The death itself is
        // drained first so its timestamp is the anchor.)
        assert_app(&app);
        let after_copy2 = counter.counter().unwrap();
        assert_ne!(after_copy2, after_copy);
        app.destroy_window(app_win).unwrap();
        app.flush().unwrap();
        let _ = app.get_selection_owner(clipboard).unwrap().reply().unwrap();
        assert_eq!(counter.counter(), Some(after_copy2));
        let preserver = spawn_preserver();
        assert_eq!(counter.counter(), Some(after_copy2));
        kill_preserver(preserver);
        // Slow preserver: asserting well past the grace
        // window after the death counts — the residual no
        // timing heuristic can separate from a genuine copy
        // by that process.
        std::thread::sleep(Duration::from_millis(700));
        let preserver = spawn_preserver();
        assert_ne!(counter.counter(), Some(after_copy2));
        kill_preserver(preserver);
    }

    /// Fingerprint verdicts against real serving owners in
    /// second processes — run alone under a virtual display:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux_x11_clipboard::tests::x11_clipboard_counter_fingerprint_verdicts`
    ///
    /// A preserver re-owning identical text well past the
    /// grace window after the owner's death is suppressed by
    /// the fingerprint (timing alone counted it, as the
    /// unclaimed-preserver test above pins for a non-serving
    /// owner); a genuine different-text assertion inside the
    /// grace window counts despite the timing pattern.
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn x11_clipboard_counter_fingerprint_verdicts() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        // Fork an owner serving `text` as UTF8_STRING and
        // holding CLIPBOARD until killed; returns its pid
        // once the assertion is visible on the server.
        fn spawn_owner(text: &'static str) -> i32 {
            spawn_owner_script(text, None).0
        }
        // Owner that, `delay` after asserting, switches the
        // text it serves and re-asserts ownership from the
        // same window, signalling again on the returned fd:
        // a preserver whose slow takeover lands while the
        // copied owner is still alive.
        fn spawn_preserver(
            text: &'static str,
            then_text: &'static str,
            delay: Duration,
        ) -> (i32, i32) {
            let (pid, fd) = spawn_owner_script(text, Some((then_text, delay)));
            (pid, fd.expect("scripted owner signals twice"))
        }
        fn spawn_owner_script(
            text: &'static str,
            then: Option<(&'static str, Duration)>,
        ) -> (i32, Option<i32>) {
            use x11rb::protocol::xproto::{PropMode, SelectionNotifyEvent, SELECTION_NOTIFY_EVENT};
            use x11rb::wrapper::ConnectionExt as _;
            let mut fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                unsafe { libc::close(fds[0]) };
                let (conn, screen) = x11rb::connect(None).unwrap();
                let root = conn.setup().roots[screen].root;
                let intern = |name: &str| {
                    conn.intern_atom(false, name.as_bytes())
                        .unwrap()
                        .reply()
                        .unwrap()
                        .atom
                };
                let clipboard = intern("CLIPBOARD");
                let utf8 = intern("UTF8_STRING");
                let win = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::COPY_FROM_PARENT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                conn.set_selection_owner(win, clipboard, Time::CURRENT_TIME)
                    .unwrap();
                conn.flush().unwrap();
                assert_eq!(
                    conn.get_selection_owner(clipboard)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .owner,
                    win
                );
                let byte = [1u8; 1];
                unsafe { libc::write(fds[1], byte.as_ptr().cast(), 1) };
                let mut text = text;
                let mut switch_at = then.map(|(_, delay)| Instant::now() + delay);
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    if switch_at.is_some_and(|at| Instant::now() >= at) {
                        text = then.expect("switch scheduled").0;
                        switch_at = None;
                        let _ = conn.set_selection_owner(win, clipboard, Time::CURRENT_TIME);
                        let _ = conn.flush();
                        unsafe { libc::write(fds[1], byte.as_ptr().cast(), 1) };
                    }
                    match conn.poll_for_event() {
                        Ok(Some(Event::SelectionRequest(event))) => {
                            let mut property = u32::from(AtomEnum::NONE);
                            if event.target == utf8 {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    event.target,
                                    text.as_bytes(),
                                );
                                property = event.property;
                            }
                            let _ = conn.send_event(
                                false,
                                event.requestor,
                                EventMask::NO_EVENT,
                                SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: event.sequence,
                                    time: event.time,
                                    requestor: event.requestor,
                                    selection: event.selection,
                                    target: event.target,
                                    property,
                                },
                            );
                            let _ = conn.flush();
                        }
                        Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                        Err(_) => break,
                    }
                }
                unsafe { libc::_exit(0) };
            }
            unsafe { libc::close(fds[1]) };
            let mut byte = [0u8; 1];
            let read = unsafe { libc::read(fds[0], byte.as_mut_ptr().cast(), 1) };
            assert_eq!(read, 1, "owner child did not assert");
            if then.is_some() {
                (pid, Some(fds[0]))
            } else {
                unsafe { libc::close(fds[0]) };
                (pid, None)
            }
        }
        fn kill_owner(pid: i32) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
        }

        let mut counter = ClipboardChangeCounter::new();
        let baseline = counter
            .counter()
            .expect("Xvfb provides XFixes + XRes, counter must be offered");
        // Owner copies; the poll that counts it also captures
        // its text fingerprint while it is still current.
        let owner = spawn_owner("hello-preserve");
        let after_copy = counter.counter().unwrap();
        assert_ne!(after_copy, baseline);
        // Owner dies; the death alone does not count.
        kill_owner(owner);
        assert_eq!(counter.counter(), Some(after_copy));
        // Slow preserver, well past the grace window, serving
        // identical text: suppressed by the fingerprint,
        // earning its process a preserver strike. It stays
        // alive and re-asserts below, serving the next
        // copy's text.
        std::thread::sleep(Duration::from_millis(700));
        let (preserver, preserver_fd) =
            spawn_preserver("hello-preserve", "other-copy", Duration::from_secs(4));
        assert_eq!(counter.counter(), Some(after_copy));
        // A genuine copy of different text counts, and its
        // fingerprint is captured at that poll...
        let copy = spawn_owner("world-copy");
        let after_world = counter.counter().unwrap();
        assert_ne!(after_world, after_copy);
        // ...so a different owner asserting different text
        // inside the grace window counts too, where timing
        // alone suppressed it.
        let other = spawn_owner("other-copy");
        let after_other = counter.counter().unwrap();
        assert_ne!(after_other, after_world);
        // The strike-carrying preserver now re-asserts
        // slowly, serving text identical to the anchored
        // contents while their owner is still alive:
        // suppressed by pattern history plus identical
        // text, where a process with no strike would count
        // as a same-text re-copy.
        let mut byte = [0u8; 1];
        let read = unsafe { libc::read(preserver_fd, byte.as_mut_ptr().cast(), 1) };
        assert_eq!(read, 1, "preserver child did not re-assert");
        unsafe { libc::close(preserver_fd) };
        assert_eq!(counter.counter(), Some(after_other));
        kill_owner(copy);
        kill_owner(other);
        kill_owner(preserver);
    }

    /// Rich-format fingerprint verdicts against real
    /// serving owners in second processes — run alone under
    /// a virtual display:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux_x11_clipboard::tests::x11_clipboard_counter_rich_verdicts`
    ///
    /// Identical text after the anchored owner's death is
    /// suppressed as a preserve when the rich formats are
    /// byte-identical, but counts when `text/html` bytes
    /// differ from the anchor's own or an `image/png` the
    /// anchor never offered appears — contents the snapshot
    /// never held.
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn x11_clipboard_counter_rich_verdicts() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        // Fork an owner serving `text`, optionally `html`
        // and an `image/png`, with a truthful TARGETS list;
        // returns its pid once the assertion is visible.
        fn spawn_rich_owner(text: &'static str, html: Option<&'static str>, image: bool) -> i32 {
            use x11rb::protocol::xproto::{PropMode, SelectionNotifyEvent, SELECTION_NOTIFY_EVENT};
            use x11rb::wrapper::ConnectionExt as _;
            let mut fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                unsafe { libc::close(fds[0]) };
                let (conn, screen) = x11rb::connect(None).unwrap();
                let root = conn.setup().roots[screen].root;
                let intern = |name: &str| {
                    conn.intern_atom(false, name.as_bytes())
                        .unwrap()
                        .reply()
                        .unwrap()
                        .atom
                };
                let clipboard = intern("CLIPBOARD");
                let targets = intern("TARGETS");
                let utf8 = intern("UTF8_STRING");
                let html_atom = intern("text/html");
                let png = intern("image/png");
                let mut offered = vec![targets, utf8];
                if html.is_some() {
                    offered.push(html_atom);
                }
                if image {
                    offered.push(png);
                }
                let win = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::COPY_FROM_PARENT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                conn.set_selection_owner(win, clipboard, Time::CURRENT_TIME)
                    .unwrap();
                conn.flush().unwrap();
                assert_eq!(
                    conn.get_selection_owner(clipboard)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .owner,
                    win
                );
                let byte = [1u8; 1];
                unsafe { libc::write(fds[1], byte.as_ptr().cast(), 1) };
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    match conn.poll_for_event() {
                        Ok(Some(Event::SelectionRequest(event))) => {
                            let mut property = u32::from(AtomEnum::NONE);
                            if event.target == targets {
                                let _ = conn.change_property32(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    AtomEnum::ATOM,
                                    &offered,
                                );
                                property = event.property;
                            } else if event.target == utf8 {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    event.target,
                                    text.as_bytes(),
                                );
                                property = event.property;
                            } else if event.target == html_atom {
                                if let Some(html) = html {
                                    let _ = conn.change_property8(
                                        PropMode::REPLACE,
                                        event.requestor,
                                        event.property,
                                        event.target,
                                        html.as_bytes(),
                                    );
                                    property = event.property;
                                }
                            } else if event.target == png && image {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    event.target,
                                    b"\x89PNG-fake",
                                );
                                property = event.property;
                            }
                            let _ = conn.send_event(
                                false,
                                event.requestor,
                                EventMask::NO_EVENT,
                                SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: event.sequence,
                                    time: event.time,
                                    requestor: event.requestor,
                                    selection: event.selection,
                                    target: event.target,
                                    property,
                                },
                            );
                            let _ = conn.flush();
                        }
                        Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                        Err(_) => break,
                    }
                }
                unsafe { libc::_exit(0) };
            }
            unsafe { libc::close(fds[1]) };
            let mut byte = [0u8; 1];
            let read = unsafe { libc::read(fds[0], byte.as_mut_ptr().cast(), 1) };
            unsafe { libc::close(fds[0]) };
            assert_eq!(read, 1, "rich owner child did not assert");
            pid
        }
        fn kill_owner(pid: i32) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
        }

        let mut counter = ClipboardChangeCounter::new();
        let baseline = counter
            .counter()
            .expect("Xvfb provides XFixes + XRes, counter must be offered");
        // Anchor copy with rich formats; the counting poll
        // captures text + rich fingerprints.
        let anchor = spawn_rich_owner("same-text", Some("<b>same-text</b>"), false);
        let after_anchor = counter.counter().unwrap();
        assert_ne!(after_anchor, baseline);
        // Owner dies; a slow identical-text assertion whose
        // html bytes differ counts, where text alone read
        // it as a preserve.
        kill_owner(anchor);
        assert_eq!(counter.counter(), Some(after_anchor));
        std::thread::sleep(Duration::from_millis(700));
        let rich_copy = spawn_rich_owner("same-text", Some("<i>same-text</i>"), false);
        let after_rich = counter.counter().unwrap();
        assert_ne!(after_rich, after_anchor);
        // That copy anchors now; after its death, identical
        // text with byte-identical html is the preserve
        // shape and stays suppressed.
        kill_owner(rich_copy);
        assert_eq!(counter.counter(), Some(after_rich));
        std::thread::sleep(Duration::from_millis(700));
        let preserver = spawn_rich_owner("same-text", Some("<i>same-text</i>"), false);
        assert_eq!(counter.counter(), Some(after_rich));
        // Still the death shape against the same anchor,
        // but now an image the anchor never offered
        // appears beside the identical text: counts.
        let image_copy = spawn_rich_owner("same-text", Some("<i>same-text</i>"), true);
        assert_ne!(counter.counter(), Some(after_rich));
        kill_owner(preserver);
        kill_owner(image_copy);
    }

    /// Trigger-time `TIMESTAMP` verdicts against real
    /// serving owners in second processes — run alone
    /// under a virtual display:
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux_x11_clipboard::tests::x11_clipboard_counter_trigger_timestamp`
    ///
    /// The anchor serves no `TIMESTAMP` at all. A slow
    /// identical-text assertion reporting the anchored
    /// assertion's exact event millisecond as its
    /// acquisition time is suppressed as a preserver
    /// reacting to that event; the neighbouring value
    /// counts, as a genuine copy triggered beside the
    /// anchor does.
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn x11_clipboard_counter_trigger_timestamp() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        // Fork an owner serving `text` as UTF8_STRING and,
        // when `acquired` is set, that value as its
        // `TIMESTAMP`; refusing `TIMESTAMP` otherwise.
        // Returns its pid once the assertion is visible and,
        // when `report_assertion` is set, the server
        // timestamp of its own assertion event — the value
        // a preserver reacting to that event would stamp.
        fn spawn_owner(
            text: &'static str,
            acquired: Option<u32>,
            report_assertion: bool,
        ) -> (i32, Option<u32>) {
            use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
            use x11rb::protocol::xproto::{PropMode, SelectionNotifyEvent, SELECTION_NOTIFY_EVENT};
            use x11rb::wrapper::ConnectionExt as _;
            let mut fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                unsafe { libc::close(fds[0]) };
                let (conn, screen) = x11rb::connect(None).unwrap();
                let root = conn.setup().roots[screen].root;
                let intern = |name: &str| {
                    conn.intern_atom(false, name.as_bytes())
                        .unwrap()
                        .reply()
                        .unwrap()
                        .atom
                };
                let clipboard = intern("CLIPBOARD");
                let utf8 = intern("UTF8_STRING");
                let timestamp = intern("TIMESTAMP");
                let win = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::COPY_FROM_PARENT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                if report_assertion {
                    conn.xfixes_query_version(6, 0).unwrap().reply().unwrap();
                    conn.xfixes_select_selection_input(
                        win,
                        clipboard,
                        SelectionEventMask::SET_SELECTION_OWNER,
                    )
                    .unwrap()
                    .check()
                    .unwrap();
                }
                conn.set_selection_owner(win, clipboard, Time::CURRENT_TIME)
                    .unwrap();
                conn.flush().unwrap();
                assert_eq!(
                    conn.get_selection_owner(clipboard)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .owner,
                    win
                );
                if report_assertion {
                    // The assertion event for this window,
                    // as a preserver watching the selection
                    // would receive it.
                    let deadline = Instant::now() + Duration::from_secs(10);
                    let mut assertion = None;
                    while Instant::now() < deadline && assertion.is_none() {
                        match conn.poll_for_event() {
                            Ok(Some(Event::XfixesSelectionNotify(event))) if event.owner == win => {
                                assertion = Some(event.timestamp);
                            }
                            Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                            Err(_) => break,
                        }
                    }
                    let assertion = assertion.expect("own assertion event");
                    unsafe { libc::write(fds[1], assertion.to_ne_bytes().as_ptr().cast(), 4) };
                } else {
                    let byte = [1u8; 1];
                    unsafe { libc::write(fds[1], byte.as_ptr().cast(), 1) };
                }
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    match conn.poll_for_event() {
                        Ok(Some(Event::SelectionRequest(event))) => {
                            let mut property = u32::from(AtomEnum::NONE);
                            if event.target == utf8 {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    event.target,
                                    text.as_bytes(),
                                );
                                property = event.property;
                            } else if event.target == timestamp {
                                if let Some(acquired) = acquired {
                                    let _ = conn.change_property32(
                                        PropMode::REPLACE,
                                        event.requestor,
                                        event.property,
                                        AtomEnum::INTEGER,
                                        &[acquired],
                                    );
                                    property = event.property;
                                }
                            }
                            let _ = conn.send_event(
                                false,
                                event.requestor,
                                EventMask::NO_EVENT,
                                SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: event.sequence,
                                    time: event.time,
                                    requestor: event.requestor,
                                    selection: event.selection,
                                    target: event.target,
                                    property,
                                },
                            );
                            let _ = conn.flush();
                        }
                        Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                        Err(_) => break,
                    }
                }
                unsafe { libc::_exit(0) };
            }
            unsafe { libc::close(fds[1]) };
            let assertion = if report_assertion {
                let mut bytes = [0u8; 4];
                let mut read = 0;
                while read < 4 {
                    let n =
                        unsafe { libc::read(fds[0], bytes[read..].as_mut_ptr().cast(), 4 - read) };
                    assert!(n > 0, "owner child did not report its assertion");
                    read += n as usize;
                }
                Some(u32::from_ne_bytes(bytes))
            } else {
                let mut byte = [0u8; 1];
                assert_eq!(
                    unsafe { libc::read(fds[0], byte.as_mut_ptr().cast(), 1) },
                    1
                );
                None
            };
            unsafe { libc::close(fds[0]) };
            (pid, assertion)
        }
        fn kill_owner(pid: i32) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
        }

        let mut counter = ClipboardChangeCounter::new();
        let baseline = counter
            .counter()
            .expect("Xvfb provides XFixes + XRes, counter must be offered");
        // Anchor copy serving no `TIMESTAMP`; the counting
        // poll captures its text fingerprint.
        let (anchor, assertion) = spawn_owner("trigger-text", None, true);
        let assertion = assertion.expect("anchor assertion timestamp");
        let after_anchor = counter.counter().unwrap();
        assert_ne!(after_anchor, baseline);
        // Slow identical-text assertion stamped with the
        // anchored assertion's exact event millisecond,
        // anchored owner still alive: suppressed.
        std::thread::sleep(Duration::from_millis(700));
        let (preserver, _) = spawn_owner("trigger-text", Some(assertion), false);
        assert_eq!(counter.counter(), Some(after_anchor));
        // A genuine copy of different text anchors next...
        let (copy, copy_assertion) = spawn_owner("other-text", None, true);
        let copy_assertion = copy_assertion.expect("copy assertion timestamp");
        let after_copy = counter.counter().unwrap();
        assert_ne!(after_copy, after_anchor);
        // ...and a slow identical-text assertion stamped a
        // millisecond after that anchor's event counts:
        // exactness is the whole signal.
        std::thread::sleep(Duration::from_millis(700));
        let (neighbour, _) = spawn_owner("other-text", Some(copy_assertion.wrapping_add(1)), false);
        assert_ne!(counter.counter(), Some(after_copy));
        kill_owner(anchor);
        kill_owner(preserver);
        kill_owner(copy);
        kill_owner(neighbour);
    }

    /// A fake selection owner for the Xvfb round-trip below:
    /// serves `serves` by format name, refusing everything else,
    /// including a real `INCR` chunk flow.
    enum Serve {
        Data(Vec<u8>),
        Incr { declared: u32, chunks: Vec<Vec<u8>> },
    }

    struct FakeOwner {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeOwner {
        fn spawn(serves: Vec<(&'static str, Serve)>) -> Self {
            use std::collections::HashMap;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{mpsc, Arc};
            use x11rb::protocol::xproto::{
                ChangeWindowAttributesAux, PropMode, SelectionNotifyEvent, SELECTION_NOTIFY_EVENT,
            };
            use x11rb::wrapper::ConnectionExt as _;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            let (ready_tx, ready_rx) = mpsc::channel::<()>();
            let handle = std::thread::spawn(move || {
                let (conn, screen_num) = x11rb::connect(None).unwrap();
                let root = conn.setup().roots[screen_num].root;
                let intern = |name: &str| {
                    conn.intern_atom(false, name.as_bytes())
                        .unwrap()
                        .reply()
                        .unwrap()
                        .atom
                };
                let clipboard = intern("CLIPBOARD");
                let targets = intern("TARGETS");
                let incr = intern("INCR");
                let serves: HashMap<u32, Arc<Serve>> = serves
                    .into_iter()
                    .map(|(name, serve)| (intern(name), Arc::new(serve)))
                    .collect();
                // A real owner answers TARGETS with every format
                // it serves, itself included, typed ATOM.
                let mut target_atoms: Vec<u32> = serves.keys().copied().collect();
                target_atoms.push(targets);
                let win = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::COPY_FROM_PARENT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                conn.set_selection_owner(win, clipboard, Time::CURRENT_TIME)
                    .unwrap();
                conn.flush().unwrap();
                // Sync round-trip: ownership is visible before the
                // test starts reading.
                assert_eq!(
                    conn.get_selection_owner(clipboard)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .owner,
                    win
                );
                ready_tx.send(()).unwrap();
                // In-flight INCR transfer: (requestor, property,
                // target, chunks, next index).
                let mut incr_state: Option<(u32, u32, u32, Arc<Serve>, usize)> = None;
                while !stop_thread.load(Ordering::SeqCst) {
                    let event = match conn.poll_for_event() {
                        Ok(Some(event)) => event,
                        Ok(None) => {
                            std::thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(_) => break,
                    };
                    match event {
                        Event::SelectionRequest(event) => {
                            let mut property = u32::from(AtomEnum::NONE);
                            if event.target == targets {
                                let _ = conn.change_property32(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    AtomEnum::ATOM,
                                    &target_atoms,
                                );
                                property = event.property;
                            } else if let Some(serve) = serves.get(&event.target) {
                                match &**serve {
                                    Serve::Data(bytes) => {
                                        let _ = conn.change_property8(
                                            PropMode::REPLACE,
                                            event.requestor,
                                            event.property,
                                            event.target,
                                            bytes,
                                        );
                                        property = event.property;
                                    }
                                    Serve::Incr { declared, .. } => {
                                        let _ = conn.change_window_attributes(
                                            event.requestor,
                                            &ChangeWindowAttributesAux::new()
                                                .event_mask(EventMask::PROPERTY_CHANGE),
                                        );
                                        let _ = conn.change_property(
                                            PropMode::REPLACE,
                                            event.requestor,
                                            event.property,
                                            incr,
                                            32,
                                            1,
                                            &declared.to_ne_bytes(),
                                        );
                                        incr_state = Some((
                                            event.requestor,
                                            event.property,
                                            event.target,
                                            Arc::clone(serve),
                                            0,
                                        ));
                                        property = event.property;
                                    }
                                }
                            }
                            let _ = conn.send_event(
                                false,
                                event.requestor,
                                EventMask::NO_EVENT,
                                SelectionNotifyEvent {
                                    response_type: SELECTION_NOTIFY_EVENT,
                                    sequence: event.sequence,
                                    time: event.time,
                                    requestor: event.requestor,
                                    selection: event.selection,
                                    target: event.target,
                                    property,
                                },
                            );
                            let _ = conn.flush();
                        }
                        Event::PropertyNotify(event) => {
                            let Some((requestor, property, target, serve, next)) = &mut incr_state
                            else {
                                continue;
                            };
                            if event.window != *requestor
                                || event.atom != *property
                                || event.state != Property::DELETE
                            {
                                continue;
                            }
                            let Serve::Incr { chunks, .. } = &**serve else {
                                continue;
                            };
                            let chunk: &[u8] = chunks.get(*next).map_or(&[], |c| c);
                            let done = chunk.is_empty();
                            let _ = conn.change_property8(
                                PropMode::REPLACE,
                                *requestor,
                                *property,
                                *target,
                                chunk,
                            );
                            let _ = conn.flush();
                            *next += 1;
                            if done {
                                incr_state = None;
                            }
                        }
                        _ => {}
                    }
                }
                let _ = conn.set_selection_owner(
                    u32::from(AtomEnum::NONE),
                    clipboard,
                    Time::CURRENT_TIME,
                );
                let _ = conn.flush();
            });
            ready_rx.recv().unwrap();
            Self {
                stop,
                handle: Some(handle),
            }
        }

        fn stop(mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    /// Real X11 round-trip against a fake owner — run alone
    /// under a virtual display (it owns the CLIPBOARD selection):
    /// `xvfb-run -a cargo test -p openrecorder-engine --lib --
    /// --ignored --exact
    /// backends::linux_x11_clipboard::tests::x11_capped_clipboard_round_trip`
    #[test]
    #[ignore = "needs an X11 DISPLAY (xvfb-run); owns CLIPBOARD, run alone"]
    fn x11_capped_clipboard_round_trip() {
        assert!(std::env::var_os("DISPLAY").is_some(), "DISPLAY required");
        let read = |cap: usize| clipboard_get_text_capped(cap).unwrap();

        // Plain property, larger than one drain chunk: refused
        // from the peeked size, exact at the cap.
        let owner = FakeOwner::spawn(vec![("UTF8_STRING", Serve::Data(vec![b'a'; 300_000]))]);
        assert_eq!(read(1_000), ClipboardTextRead::TooLarge);
        assert_eq!(read(299_999), ClipboardTextRead::TooLarge);
        assert_eq!(
            read(300_000),
            ClipboardTextRead::Text(Some("a".repeat(300_000)))
        );
        owner.stop();

        // INCR: the declared lower bound alone refuses; at the
        // cap the chunks assemble exactly.
        let owner = FakeOwner::spawn(vec![(
            "UTF8_STRING",
            Serve::Incr {
                declared: 150_000,
                chunks: vec![vec![b'b'; 50_000]; 3],
            },
        )]);
        assert_eq!(read(149_999), ClipboardTextRead::TooLarge);
        assert_eq!(
            read(150_000),
            ClipboardTextRead::Text(Some("b".repeat(150_000)))
        );
        owner.stop();

        // INCR with an understated lower bound: refused
        // mid-transfer once the accumulated chunks pass the cap,
        // and the abort leaves the owner able to serve the next
        // read in full.
        let owner = FakeOwner::spawn(vec![(
            "UTF8_STRING",
            Serve::Incr {
                declared: 10,
                chunks: vec![vec![b'c'; 60_000]; 2],
            },
        )]);
        assert_eq!(read(100_000), ClipboardTextRead::TooLarge);
        assert_eq!(
            read(120_000),
            ClipboardTextRead::Text(Some("c".repeat(120_000)))
        );
        owner.stop();

        // STRING-only owner: refused UTF-8 formats fall through
        // to Latin-1, and the cap is on the expanded UTF-8.
        let owner = FakeOwner::spawn(vec![("STRING", Serve::Data(vec![0xe9, 0xe9, b'a']))]);
        assert_eq!(read(4), ClipboardTextRead::TooLarge);
        assert_eq!(read(5), ClipboardTextRead::Text(Some("ééa".to_owned())));
        owner.stop();

        // Invalid UTF-8 in an advertised text format is a
        // failed read in-cap (not empty text); oversize is
        // reported by size before decoding.
        let owner = FakeOwner::spawn(vec![("UTF8_STRING", Serve::Data(vec![0xff]))]);
        assert_eq!(read(8), ClipboardTextRead::Text(None));
        assert_eq!(read(0), ClipboardTextRead::TooLarge);
        owner.stop();

        // Non-text detection from TARGETS: an image beside the
        // text is positive evidence a text-only snapshot would
        // lose it; text-only and no owner are positively clean.
        let owner = FakeOwner::spawn(vec![
            ("UTF8_STRING", Serve::Data(b"caption".to_vec())),
            ("image/png", Serve::Data(vec![0x89, b'P', b'N', b'G'])),
        ]);
        assert_eq!(clipboard_has_non_text_content(), Some(true));
        owner.stop();
        let owner = FakeOwner::spawn(vec![("UTF8_STRING", Serve::Data(b"text".to_vec()))]);
        assert_eq!(clipboard_has_non_text_content(), Some(false));
        owner.stop();
        assert_eq!(clipboard_has_non_text_content(), Some(false));

        // No owner at all: empty-but-readable, never an error.
        assert_eq!(read(10), ClipboardTextRead::Text(Some(String::new())));

        // Through the host wiring, against the in-process
        // clipboard owner the uncapped path writes through.
        use crate::host::PlatformHost as _;
        let host = crate::backends::LinuxHost::new();
        assert!(host.clipboard_try_set_text("host-clip"));
        assert_eq!(
            host.clipboard_get_text_capped(4),
            ClipboardTextRead::TooLarge
        );
        assert_eq!(
            host.clipboard_get_text_capped(9),
            ClipboardTextRead::Text(Some("host-clip".to_owned()))
        );
        host.clipboard_clear();
        assert_eq!(
            host.clipboard_get_text_capped(0),
            ClipboardTextRead::Text(Some(String::new()))
        );
    }
}
