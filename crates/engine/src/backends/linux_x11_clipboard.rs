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

struct Reader {
    conn: RustConnection,
    win: u32,
    clipboard: u32,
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
        // Clear any stale value so the owner's write is the one
        // observed, then ask for the conversion.
        let _ = self.conn.delete_property(self.win, self.property);
        if self
            .conn
            .convert_selection(
                self.win,
                self.clipboard,
                format,
                self.property,
                Time::CURRENT_TIME,
            )
            .is_err()
            || self.conn.flush().is_err()
        {
            return FormatOutcome::Failed;
        }
        let deadline = Instant::now() + NOTIFY_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                // No answer for this format; move on to the next
                // format, but flag it: if none answers, this was
                // a stalled owner, not an empty clipboard.
                return FormatOutcome::TimedOut;
            }
            let event = match self.conn.poll_for_event() {
                Ok(Some(event)) => event,
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(_) => return FormatOutcome::Failed,
            };
            let Event::SelectionNotify(event) = event else {
                continue;
            };
            if event.requestor != self.win || event.selection != self.clipboard {
                continue;
            }
            if event.property == u32::from(AtomEnum::NONE) || event.target != format {
                return FormatOutcome::Refused;
            }
            return self.read_selection_value(format, latin1, max_bytes);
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
                let incr = intern("INCR");
                let serves: HashMap<u32, Arc<Serve>> = serves
                    .into_iter()
                    .map(|(name, serve)| (intern(name), Arc::new(serve)))
                    .collect();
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
                            if let Some(serve) = serves.get(&event.target) {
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
