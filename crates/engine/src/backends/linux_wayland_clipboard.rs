//! Wayland-native text clipboard through the xdg-desktop-portal
//! Clipboard interface (`org.freedesktop.portal.Clipboard` v1),
//! riding the combined RemoteDesktop+ScreenCast session
//! `linux_wayland.rs` already establishes for injection/capture.
//!
//! Why the portal and not `arboard`'s `wayland-data-control`
//! feature (checked against arboard 3.7.0 / wl-clipboard-rs 0.9.5
//! sources): the Clipboard portal has no session of its own — it
//! extends a RemoteDesktop (or InputCapture) session, and
//! `RequestClipboard` must be called before that session's
//! `Start`, with the verdict reported as `clipboard_enabled` in
//! the `Start` results. Attaching it to the existing combined
//! session therefore costs no second consent dialog and no new
//! restore-token flow (an unrestorable token just re-prompts, per
//! the RemoteDesktop spec); a failure to request or enable the
//! clipboard degrades clipboard commands only and must never take
//! injection/capture down with it. The data-control route was
//! rejected: it is a privileged protocol GNOME does not offer
//! regular clients (so it would miss exactly the desktops where
//! the RemoteDesktop portal exists), and arboard picks it
//! internally whenever `WAYLAND_DISPLAY` is set, which would
//! silently change clipboard behaviour in XWayland sessions that
//! must keep the X11 selection. wlroots compositors ship no
//! RemoteDesktop portal, so clipboard stays a warned no-op there
//! (data-control would work on wlroots — a possible later slice,
//! not silently mixed in here).
//!
//! Ownership model, honestly: `SetSelection` advertises MIME
//! types and the portal asks us for the bytes later via
//! `SelectionTransfer` (serial) -> `SelectionWrite` (fd) ->
//! `SelectionWriteDone`. The selection therefore lives only while
//! this session/process does — same as the X11 arboard owner.
//! Reading is `SelectionRead(mime)` -> fd, drained with a deadline
//! so a stalled owner cannot wedge playback. When this session is
//! the owner we answer from our own copy instead of reading
//! ourselves back through the portal.
//!
//! A clipboard-only macro on Wayland-native establishes the full
//! RemoteDesktop+ScreenCast session (consent dialog) on its first
//! clipboard command, exactly like a FIND PIXEL macro does for
//! capture: the spec offers no standalone clipboard session, and
//! silently no-opping SET/IF CLIPBOARD was the old behaviour this
//! replaces.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

use super::linux_wayland::{err, PortalResult, PORTAL_DEST, PORTAL_PATH};
use crate::host::ClipboardTextRead;

pub(crate) const CLIPBOARD_IFACE: &str = "org.freedesktop.portal.Clipboard";

/// MIME types we advertise for text we own, best first. Both are
/// the spellings Wayland compositors/clients conventionally offer
/// for UTF-8 text.
const TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];

/// Spellings probed, best first, when no owner signal has been
/// seen yet and there is no advertised list to pick from. When
/// the owner is known, [`pick_read_mime`] parses its advertised
/// types instead (MIME essence/parameter names and charset
/// values are case-insensitive, whitespace around `;`/`=` and a
/// quoted charset value are ordinary spellings, and extra
/// parameters may sit either side of `charset`) and asks for
/// the owner's exact spelling. Probing can only guess exact
/// spellings, so it tries the common UTF-8 ones, then the
/// legacy X11 target names some owners still advertise through
/// the portal.
const PROBE_TEXT_MIME_TYPES: [&str; 8] = [
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "text/plain; charset=utf-8",
    "text/plain; charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// Cap on an uncapped clipboard read: a macro comparing clipboard
/// text never needs more, and an unbounded drain is a memory DoS
/// from whichever app owns the selection. A caller with its own
/// bound (editor paste) passes it to
/// [`PortalClipboard::get_text_capped`] instead.
const MAX_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024;
/// Deadline for draining a `SelectionRead` fd.
const READ_DEADLINE: Duration = Duration::from_secs(5);
/// Deadline for writing a `SelectionTransfer` fd: a requester that
/// stops reading must not pin the serving thread (and its fd)
/// forever, mirroring the read side.
const WRITE_DEADLINE: Duration = Duration::from_secs(5);

/// Clipboard availability on a portal session, for diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortalClipboardStatus {
    /// `clipboard_enabled` was granted; get/set go through the
    /// portal. `session_is_owner` is the last known ownership.
    Enabled { session_is_owner: bool },
    /// Requested but not granted (no Clipboard implementation,
    /// declined, older portal): clipboard commands degrade with
    /// this reason, injection/capture are unaffected.
    Unavailable { reason: String },
}

#[derive(Default)]
struct ClipboardState {
    /// Text this session advertised via `SetSelection`, served on
    /// `SelectionTransfer`. Cleared when another owner takes over.
    own_text: Option<String>,
    /// Last `SelectionOwnerChanged` verdict; also set
    /// optimistically by our own `SetSelection`.
    session_is_owner: bool,
    /// MIME types from the last `SelectionOwnerChanged`, when the
    /// owner is someone else. `None` = no signal seen yet (the
    /// spec does not promise an initial one), so reads must probe.
    owner_mime_types: Option<Vec<String>>,
}

/// A clipboard client bound to one started portal session.
/// Dropping it stops serving transfers (the listener thread checks
/// `alive` per message; the thread itself is parked on the signal
/// iterator like the hotkey listeners and dies with the process
/// or the bus connection).
pub struct PortalClipboard {
    conn: Connection,
    session: OwnedObjectPath,
    state: Arc<Mutex<ClipboardState>>,
    alive: Arc<AtomicBool>,
}

impl Drop for PortalClipboard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

/// `Clipboard.RequestClipboard(session, {})` — must be called
/// before the session's `Start`. Errors are returned, not fatal:
/// the caller records them and lets the session start without
/// clipboard (older portal, no Clipboard implementation).
pub(crate) fn request_clipboard(conn: &Connection, session: &OwnedObjectPath) -> PortalResult<()> {
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(CLIPBOARD_IFACE),
        "RequestClipboard",
        &(session.clone(), options),
    )
    .map(|_| ())
    .map_err(|e| err("portal RequestClipboard call", e))
}

impl PortalClipboard {
    /// Bind to a started session whose `Start` results reported
    /// `clipboard_enabled = true`, and spawn the signal listener
    /// that serves `SelectionTransfer` and tracks ownership.
    pub fn start(conn: Connection, session: OwnedObjectPath) -> Self {
        let state = Arc::new(Mutex::new(ClipboardState::default()));
        let alive = Arc::new(AtomicBool::new(true));
        spawn_listener(
            conn.clone(),
            session.clone(),
            Arc::clone(&state),
            Arc::clone(&alive),
        );
        Self {
            conn,
            session,
            state,
            alive,
        }
    }

    pub fn status(&self) -> PortalClipboardStatus {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        PortalClipboardStatus::Enabled {
            session_is_owner: state.session_is_owner,
        }
    }

    /// Current clipboard text, `None` when there is no text
    /// selection (or it cannot be read). Errors are for the
    /// caller to log once; they never imply the injection session
    /// is dead, so the caller must not drop it over these.
    pub fn get_text(&self) -> PortalResult<Option<String>> {
        match self.get_text_capped(MAX_CLIPBOARD_BYTES)? {
            ClipboardTextRead::Text(text) => Ok(text),
            ClipboardTextRead::TooLarge => Err(format!(
                "portal clipboard text exceeds {MAX_CLIPBOARD_BYTES} bytes"
            )),
        }
    }

    /// [`Self::get_text`] bounded to `max_bytes`: the selection fd
    /// is drained only up to the cap (plus one chunk), so an
    /// oversize clipboard reports
    /// [`ClipboardTextRead::TooLarge`] without being materialized
    /// — and without collapsing into the empty/unreadable case a
    /// caller would silently no-op on.
    pub fn get_text_capped(&self, max_bytes: usize) -> PortalResult<ClipboardTextRead> {
        let mime_types = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.session_is_owner {
                // Reading ourselves back through the portal is not
                // the model (SelectionRead is for another owner's
                // data); our advertised copy is authoritative.
                return Ok(match &state.own_text {
                    Some(text) if text.len() > max_bytes => ClipboardTextRead::TooLarge,
                    other => ClipboardTextRead::Text(other.clone()),
                });
            }
            state.owner_mime_types.clone()
        };
        let candidates: Vec<&str> = match &mime_types {
            // Owner known: only ask for a type it advertised.
            Some(types) => pick_read_mime(types).into_iter().collect(),
            // No owner signal yet: probe every readable spelling,
            // best first — an owner offering only a legacy or
            // uppercase-charset type is still text, and a refused
            // probe folds into the empty case below.
            None => PROBE_TEXT_MIME_TYPES.to_vec(),
        };
        if candidates.is_empty() {
            // Another owner, but it offers no text format.
            return Ok(ClipboardTextRead::Text(None));
        }
        let owner_known = mime_types.is_some();
        resolve_selection_reads(
            candidates
                .into_iter()
                .map(|mime| self.selection_read(mime, max_bytes)),
            owner_known,
        )
    }

    fn selection_read(&self, mime: &str, max_bytes: usize) -> SelectionReadOutcome {
        let reply = match self.conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(CLIPBOARD_IFACE),
            "SelectionRead",
            &(self.session.clone(), mime),
        ) {
            Ok(reply) => reply,
            // The call itself was refused. Only the generic
            // `org.freedesktop.DBus.Error.Failed` reply may mean
            // "no owner / no such type" (see
            // `refusal_may_mean_no_text`); every other error kind
            // is a real read failure even before any owner
            // signal, so it must not fold into the empty case a
            // snapshot restores over.
            Err(e) => return selection_read_call_outcome(e),
        };
        // Past the call an owner answered, so every failure from
        // here is a real read failure, never an empty clipboard:
        // folding it into "no text" made a TYPE TEXT snapshot
        // restore "" over contents it never retained, with no
        // loss warning.
        let fd: ZOwnedFd = match reply.body().deserialize() {
            Ok(fd) => fd,
            Err(e) => {
                return SelectionReadOutcome::Failed(err("portal SelectionRead reply", e));
            }
        };
        let bytes = match read_fd_with_deadline(OwnedFd::from(fd), READ_DEADLINE, max_bytes) {
            Ok(bytes) => bytes,
            Err(ReadFdError::TooLarge) => {
                return SelectionReadOutcome::Read(ClipboardTextRead::TooLarge);
            }
            Err(ReadFdError::Failed(e)) => return SelectionReadOutcome::Failed(e),
        };
        let Some(text) = decode_clipboard_text(&bytes, mime) else {
            return SelectionReadOutcome::Failed(format!(
                "portal clipboard text ({mime}) is not valid UTF-8"
            ));
        };
        // Lossy/Latin-1 decoding can expand bytes past the raw
        // cap; the decoded text is what the caller's cap bounds.
        if text.len() > max_bytes {
            return SelectionReadOutcome::Read(ClipboardTextRead::TooLarge);
        }
        SelectionReadOutcome::Read(ClipboardTextRead::Text(Some(text)))
    }

    /// Whether the current owner offers non-text content
    /// (image/rich/file formats) a text-only snapshot cannot
    /// retain, for `PlatformHost::clipboard_has_non_text_content`.
    /// Our own selection is text by construction; another
    /// owner's advertised MIME types decide; no owner signal
    /// yet is no evidence (`None`), never a guessed warning.
    pub fn has_non_text_content(&self) -> Option<bool> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.session_is_owner {
            return Some(false);
        }
        state.owner_mime_types.as_ref().map(|types| {
            types
                .iter()
                .any(|t| crate::clipboard::clipboard_format_is_non_text_content(t))
        })
    }

    /// Advertise `text` as the clipboard selection. The bytes are
    /// served later, on `SelectionTransfer`, for as long as this
    /// session lives.
    pub fn set_text(&self, text: &str) -> PortalResult<()> {
        // Record ownership BEFORE the call: the portal may emit
        // SelectionOwnerChanged/SelectionTransfer as soon as it
        // processes SetSelection, and the listener thread must
        // already have the text to serve. Rolled back on error.
        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let previous = (
                state.own_text.clone(),
                state.session_is_owner,
                state.owner_mime_types.clone(),
            );
            state.own_text = Some(text.to_owned());
            state.session_is_owner = true;
            state.owner_mime_types = Some(TEXT_MIME_TYPES.iter().map(|s| s.to_string()).collect());
            previous
        };
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("mime_types", Value::from(TEXT_MIME_TYPES.to_vec()));
        let result = self.conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(CLIPBOARD_IFACE),
            "SetSelection",
            &(self.session.clone(), options),
        );
        if let Err(e) = result {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Only roll back if nothing newer replaced our state
            // meanwhile (a later set or an owner change wins).
            if state.own_text.as_deref() == Some(text) && state.session_is_owner {
                state.own_text = previous.0;
                state.session_is_owner = previous.1;
                state.owner_mime_types = previous.2;
            }
            return Err(err("portal SetSelection call", e));
        }
        Ok(())
    }

    /// Clear by advertising empty text: the spec does not define
    /// `SetSelection` with no MIME types as a clear, and an empty
    /// text selection reads back as `Some("")` like the
    /// Windows/macOS backends (and the mock) instead of vanishing.
    pub fn clear(&self) -> PortalResult<()> {
        self.set_text("")
    }
}

/// Outcome of one `SelectionRead` attempt.
enum SelectionReadOutcome {
    /// Text (or the too-large verdict) was read.
    Read(ClipboardTextRead),
    /// The `SelectionRead` call was refused with the generic
    /// failure reply that may simply mean no owner / no text
    /// type on offer. With no owner signal seen yet this is the
    /// ordinary empty/non-text clipboard; for a known text
    /// owner it is a failed read.
    Refused(String),
    /// The read really failed: an owner answered but the
    /// transfer or decode failed, or the call was refused with
    /// a specific error kind (invalid session, access denied,
    /// service gone, transport error, …) that cannot be an
    /// empty clipboard. Contents may exist that were not
    /// retained, so this is a failed read even when no owner
    /// signal was seen yet.
    Failed(String),
}

/// Whether a refused `SelectionRead` call may mean the ordinary
/// empty/non-text clipboard. The Clipboard portal spec assigns
/// no error name to "no selection owner" or "type not on
/// offer", and the implementations behind it report those
/// states — like a session without clipboard access — as the
/// generic `org.freedesktop.DBus.Error.Failed`, so that one
/// reply is genuinely ambiguous and keeps the quiet fold.
/// Every other kind carries specific semantics that an empty
/// clipboard cannot produce: `InvalidArgs` indicts the session
/// handle (the MIME types asked for are canonical constants),
/// `AccessDenied`/`NotSupported` the session's access,
/// `UnknownMethod`/`UnknownInterface`/`ServiceUnknown`/
/// `NameHasNoOwner` a vanished portal, and the timeout/
/// disconnected/IO kinds plus zbus's own transport and protocol
/// errors a broken bus connection. Folding those into "no
/// text" made a TYPE TEXT snapshot restore "" over contents it
/// never retained, with no loss warning, whenever the session
/// or portal died before the first owner signal. Error
/// messages are deliberately not matched: they are backend-,
/// version- and locale-dependent, so a generic `Failed` stays
/// ambiguous whatever its text says.
fn refusal_may_mean_no_text(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::FDO(fdo) => match &**fdo {
            zbus::fdo::Error::Failed(_) => true,
            // The fall-through wrapper: judge the error inside.
            zbus::fdo::Error::ZBus(inner) => refusal_may_mean_no_text(inner),
            _ => false,
        },
        _ => false,
    }
}

/// Classify a refused `SelectionRead` call by error kind.
fn selection_read_call_outcome(error: zbus::Error) -> SelectionReadOutcome {
    let message = err("portal SelectionRead call", &error);
    if refusal_may_mean_no_text(&error) {
        SelectionReadOutcome::Refused(message)
    } else {
        SelectionReadOutcome::Failed(message)
    }
}

/// Fold per-MIME outcomes into the read result, pulling lazily
/// so a decisive outcome (text, too-large) stops asking for
/// further spellings. A real failure (answered-but-failed
/// transfer/decode, or a specifically-kinded call refusal)
/// always reports its error; generic refusals report theirs
/// only for a known text owner — with no owner signal yet,
/// that refusal is how an empty or non-text clipboard
/// presents, and reporting "no text" lets the caller read
/// `Some("")` like the other backends instead of warning on
/// first use. Pure, for tests.
fn resolve_selection_reads(
    outcomes: impl Iterator<Item = SelectionReadOutcome>,
    owner_known: bool,
) -> PortalResult<ClipboardTextRead> {
    let mut refused = None;
    let mut failed = None;
    for outcome in outcomes {
        match outcome {
            // TooLarge is definitive for every MIME spelling of
            // the same selection; do not drain it again.
            SelectionReadOutcome::Read(read) => return Ok(read),
            SelectionReadOutcome::Refused(e) => refused = Some(e),
            // Keep the first failure; a later spelling may still
            // succeed (e.g. a Latin-1 `text/plain` beside a
            // corrupt UTF-8 one).
            SelectionReadOutcome::Failed(e) => {
                if failed.is_none() {
                    failed = Some(e);
                }
            }
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    if owner_known {
        // A known text owner whose read was refused: owner
        // vanished mid-read or the session lost clipboard
        // access. Report it so the caller can warn once instead
        // of pretending the clipboard is simply empty.
        return Err(refused.unwrap_or_else(|| "portal SelectionRead failed".to_owned()));
    }
    Ok(ClipboardTextRead::Text(None))
}

/// How a readable text type's bytes decode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextEncoding {
    /// Declared UTF-8 (`charset=utf-8`, `UTF8_STRING`): strict.
    Utf8,
    /// Unqualified `text/plain` / `TEXT`: lossy, since such an
    /// owner may not be UTF-8 in practice.
    Lossy,
    /// `STRING` / `charset=iso-8859-1`: byte-wise Latin-1.
    Latin1,
    /// `charset=us-ascii`: strict ASCII.
    Ascii,
    /// `charset=utf-16` (BOM, else big-endian per RFC 2781),
    /// `utf-16le`, or `utf-16be`: strict.
    Utf16(Utf16Kind),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Utf16Kind {
    BomOrBe,
    Le,
    Be,
}

/// A readable text type: preference rank (lower is better),
/// its decoding, and whether our own UTF-8 text may be served
/// for it. Serving is narrower than reading: the legacy names
/// keep their historical UTF-8 answer, but a `text/plain`
/// spelling declaring a non-UTF-8 charset must not be answered
/// with UTF-8 bytes.
struct TextMimeClass {
    rank: u8,
    encoding: TextEncoding,
    serve_utf8: bool,
}

/// Classify an advertised type, or `None` when it is not text
/// we can decode faithfully. Parsing follows ordinary MIME
/// spelling rules: essence and parameter names/charset values
/// are case-insensitive, whitespace may surround `;` and `=`,
/// the charset value may be quoted, and other parameters may
/// appear either side of `charset`. A `text/plain` declaring a
/// charset we do not decode (e.g. `shift_jis`) is `None`, so
/// it neither shadows a readable type nor gets decoded as
/// UTF-8 mojibake. Pure, for unit tests.
fn classify_text_mime(mime: &str) -> Option<TextMimeClass> {
    let mime = mime.trim();
    // Legacy X11 target names some owners advertise through
    // the portal. UTF8_STRING outranks unqualified text/plain:
    // it promises UTF-8, while the unqualified bytes may be a
    // legacy encoding.
    for (name, rank, encoding) in [
        ("UTF8_STRING", 1, TextEncoding::Utf8),
        ("STRING", 5, TextEncoding::Latin1),
        ("TEXT", 6, TextEncoding::Lossy),
    ] {
        if mime.eq_ignore_ascii_case(name) {
            return Some(TextMimeClass {
                rank,
                encoding,
                serve_utf8: true,
            });
        }
    }
    let mut parts = split_mime_parameters(mime);
    let essence = parts.next()?.trim();
    if !essence.eq_ignore_ascii_case("text/plain") {
        return None;
    }
    let mut charset: Option<String> = None;
    for part in parts {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") && charset.is_none() {
            charset = Some(unquote_mime_value(value.trim()).to_ascii_lowercase());
        }
    }
    let (rank, encoding, serve_utf8) = match charset.as_deref() {
        // Explicit UTF-8 beats every other spelling; the
        // unqualified form is conventionally UTF-8 on Wayland
        // but only lossy-decodable, so a lossless UTF-16
        // spelling outranks it, while a lossy legacy charset
        // (Latin-1/ASCII) ranks below it.
        Some("utf-8" | "utf8") => (0, TextEncoding::Utf8, true),
        Some("utf-16") => (2, TextEncoding::Utf16(Utf16Kind::BomOrBe), false),
        Some("utf-16le") => (2, TextEncoding::Utf16(Utf16Kind::Le), false),
        Some("utf-16be") => (2, TextEncoding::Utf16(Utf16Kind::Be), false),
        None => (3, TextEncoding::Lossy, true),
        Some("iso-8859-1" | "iso8859-1" | "iso88591" | "latin1" | "latin-1") => {
            (4, TextEncoding::Latin1, false)
        }
        Some("us-ascii" | "ascii") => (4, TextEncoding::Ascii, false),
        Some(_) => return None,
    };
    Some(TextMimeClass {
        rank,
        encoding,
        serve_utf8,
    })
}

/// Split a MIME type on `;`, keeping semicolons inside a
/// quoted parameter value with that value.
fn split_mime_parameters(mime: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, c) in mime.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&mime[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&mime[start..]);
    parts.into_iter()
}

/// Strip the quotes (and backslash escapes) from a parameter
/// value, when quoted.
fn unquote_mime_value(value: &str) -> String {
    let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return value.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Pick the MIME type to read from an owner's advertised list:
/// the best readable type the owner offers, in the owner's own
/// spelling (that is what `SelectionRead` must ask for).
/// Pure, for unit tests.
fn pick_read_mime<'a>(owner_mime_types: &'a [String]) -> Option<&'a str> {
    let mut best: Option<(u8, &str)> = None;
    for mime in owner_mime_types {
        if let Some(class) = classify_text_mime(mime) {
            if best.is_none_or(|(rank, _)| class.rank < rank) {
                best = Some((class.rank, mime.as_str()));
            }
        }
    }
    best.map(|(_, mime)| mime)
}

/// Clipboard bytes -> text, with one trailing NUL terminator
/// stripped (some owners include it). A type declaring its
/// encoding decodes strictly in that encoding: `None` is a
/// failed read, like the other backends' undecodable-text
/// case — lossy replacement would let a snapshot "restore"
/// corrupted text over the original with no warning. Only the
/// unqualified spellings stay lossy.
fn decode_clipboard_text(bytes: &[u8], mime: &str) -> Option<String> {
    let class = classify_text_mime(mime)?;
    if let TextEncoding::Utf16(kind) = class.encoding {
        return decode_utf16_clipboard_text(bytes, kind);
    }
    let bytes = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    match class.encoding {
        TextEncoding::Utf8 => std::str::from_utf8(bytes).ok().map(str::to_owned),
        TextEncoding::Ascii => bytes
            .is_ascii()
            .then(|| std::str::from_utf8(bytes).ok().map(str::to_owned))
            .flatten(),
        TextEncoding::Latin1 => Some(bytes.iter().map(|&b| b as char).collect()),
        TextEncoding::Lossy => Some(String::from_utf8_lossy(bytes).into_owned()),
        TextEncoding::Utf16(_) => unreachable!("handled above"),
    }
}

/// Strict UTF-16 decode: a BOM selects the byte order (and is
/// not part of the text), `charset=utf-16` without one is
/// big-endian, one trailing NUL character (or a lone trailing
/// NUL byte appended as a C terminator) is stripped, and odd
/// lengths / unpaired surrogates fail instead of mojibake.
fn decode_utf16_clipboard_text(bytes: &[u8], kind: Utf16Kind) -> Option<String> {
    let (bytes, little_endian) = match (kind, bytes) {
        (Utf16Kind::BomOrBe, [0xff, 0xfe, rest @ ..]) => (rest, true),
        (Utf16Kind::BomOrBe, [0xfe, 0xff, rest @ ..]) => (rest, false),
        (Utf16Kind::BomOrBe, _) => (bytes, false),
        (Utf16Kind::Le, _) => (bytes, true),
        (Utf16Kind::Be, _) => (bytes, false),
    };
    let bytes = if bytes.len() % 2 == 1 {
        bytes.strip_suffix(b"\0")?
    } else {
        bytes
    };
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    let text = String::from_utf16(&units).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Some(text.strip_suffix('\0').unwrap_or(text).to_owned())
}

/// Why draining a selection fd stopped short of EOF.
#[derive(Debug)]
enum ReadFdError {
    /// More than the caller's cap arrived; the buffer was dropped
    /// instead of growing to the selection's full size.
    TooLarge,
    Failed(String),
}

/// Drain `fd` to EOF with a deadline and a size cap. The fd is a
/// pipe to the selection owner; a stalled owner must not wedge
/// playback, so reads are non-blocking polls.
fn read_fd_with_deadline(
    fd: OwnedFd,
    deadline: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadFdError> {
    // SAFETY: fd is a valid owned descriptor; fcntl only toggles
    // O_NONBLOCK on it.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    // SAFETY: ownership of the descriptor moves into the File.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd.into_raw_fd()) };
    let start = Instant::now();
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > max_bytes {
                    return Err(ReadFdError::TooLarge);
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() >= deadline {
                    return Err(ReadFdError::Failed(
                        "portal SelectionRead timed out".to_owned(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ReadFdError::Failed(err("portal SelectionRead fd read", e))),
        }
    }
}

/// Write all of `bytes` to `fd` with a deadline, then close it
/// (the EOF the reader waits for). The fd is a pipe to the
/// selection requester; a requester that stops reading must not
/// wedge the serving thread, so writes are non-blocking polls
/// like the read side.
fn write_fd_with_deadline(fd: OwnedFd, bytes: &[u8], deadline: Duration) -> PortalResult<()> {
    // SAFETY: fd is a valid owned descriptor; fcntl only toggles
    // O_NONBLOCK on it.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    // SAFETY: ownership of the descriptor moves into the File.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd.into_raw_fd()) };
    let start = Instant::now();
    let mut written = 0;
    while written < bytes.len() {
        match file.write(&bytes[written..]) {
            Ok(0) => return Err("portal SelectionWrite fd closed".to_owned()),
            Ok(n) => written += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() >= deadline {
                    return Err("portal SelectionWrite timed out".to_owned());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(err("portal SelectionWrite fd write", e)),
        }
    }
    file.flush()
        .map_err(|e| err("portal SelectionWrite fd flush", e))
}

/// Serve `SelectionTransfer` / track `SelectionOwnerChanged` for
/// one session. Signals for other sessions (a re-established
/// session shares the bus) are ignored.
fn spawn_listener(
    conn: Connection,
    session: OwnedObjectPath,
    state: Arc<Mutex<ClipboardState>>,
    alive: Arc<AtomicBool>,
) {
    let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(CLIPBOARD_IFACE)
        .and_then(|b| b.path(PORTAL_PATH))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(iter) = MessageIterator::for_match_rule(rule, &conn, Some(16)) else {
        return;
    };
    std::thread::spawn(move || {
        for msg in iter {
            let Ok(msg) = msg else { break };
            let Some(member) = msg.header().member().map(|m| m.to_string()) else {
                continue;
            };
            match member.as_str() {
                "SelectionOwnerChanged" => {
                    let Ok((changed_session, options)) = msg
                        .body()
                        .deserialize::<(OwnedObjectPath, HashMap<String, OwnedValue>)>()
                    else {
                        continue;
                    };
                    if changed_session != session {
                        continue;
                    }
                    let is_owner = options
                        .get("session_is_owner")
                        .and_then(|v| bool::try_from(v.clone()).ok())
                        .unwrap_or(false);
                    let mime_types = options
                        .get("mime_types")
                        .and_then(|v| Vec::<String>::try_from(v.clone()).ok());
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    state.session_is_owner = is_owner;
                    if is_owner {
                        if let Some(types) = mime_types {
                            state.owner_mime_types = Some(types);
                        }
                    } else {
                        // Someone else owns it now; our copy is stale.
                        state.own_text = None;
                        state.owner_mime_types = Some(mime_types.unwrap_or_default());
                    }
                }
                "SelectionTransfer" => {
                    let Ok((transfer_session, mime, serial)) =
                        msg.body().deserialize::<(OwnedObjectPath, String, u32)>()
                    else {
                        continue;
                    };
                    if transfer_session != session {
                        continue;
                    }
                    // Writing to the requester's pipe can block on a
                    // slow reader; never stall the signal loop (an
                    // OwnerChanged behind it would be delayed).
                    let conn = conn.clone();
                    let session = session.clone();
                    let state = Arc::clone(&state);
                    let alive = Arc::clone(&alive);
                    std::thread::spawn(move || {
                        serve_transfer(&conn, &session, &state, &alive, &mime, serial);
                    });
                }
                _ => {}
            }
        }
    });
}

/// Answer one `SelectionTransfer`: `SelectionWrite` for the fd,
/// write our text, `SelectionWriteDone` with the verdict. A
/// request we cannot serve (unknown MIME type, no longer owner,
/// session dropped) is answered `success = false`, per spec.
fn serve_transfer(
    conn: &Connection,
    session: &OwnedObjectPath,
    state: &Arc<Mutex<ClipboardState>>,
    alive: &Arc<AtomicBool>,
    mime: &str,
    serial: u32,
) {
    // Serve only spellings whose bytes are the UTF-8 we hold:
    // a request for e.g. `text/plain;charset=utf-16` (never
    // advertised) must be refused, not answered with UTF-8
    // bytes the requester would decode as UTF-16 mojibake.
    let text =
        if alive.load(Ordering::SeqCst) && classify_text_mime(mime).is_some_and(|c| c.serve_utf8) {
            let state = state.lock().unwrap_or_else(|e| e.into_inner());
            if state.session_is_owner {
                state.own_text.clone()
            } else {
                None
            }
        } else {
            None
        };
    let Some(text) = text else {
        selection_write_done(conn, session, serial, false);
        return;
    };
    let fd = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(CLIPBOARD_IFACE),
            "SelectionWrite",
            &(session.clone(), serial),
        )
        .and_then(|reply| {
            reply
                .body()
                .deserialize::<ZOwnedFd>()
                .map_err(zbus::Error::from)
        });
    let success = match fd {
        // Closing the fd is the EOF the reader waits for; the
        // write helper drops it before Done so the portal can
        // finish the transfer.
        Ok(fd) => {
            write_fd_with_deadline(OwnedFd::from(fd), text.as_bytes(), WRITE_DEADLINE).is_ok()
        }
        Err(_) => false,
    };
    selection_write_done(conn, session, serial, success);
}

fn selection_write_done(conn: &Connection, session: &OwnedObjectPath, serial: u32, success: bool) {
    let _ = conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(CLIPBOARD_IFACE),
        "SelectionWriteDone",
        &(session.clone(), serial, success),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_read_mime_prefers_utf8_and_rejects_non_text() {
        let types = vec!["image/png".to_owned(), "text/plain".to_owned()];
        assert_eq!(pick_read_mime(&types), Some("text/plain"));
        let types = vec![
            "text/plain".to_owned(),
            "text/plain;charset=utf-8".to_owned(),
        ];
        assert_eq!(pick_read_mime(&types), Some("text/plain;charset=utf-8"));
        assert_eq!(pick_read_mime(&["image/png".to_owned()]), None);
        assert_eq!(pick_read_mime(&[]), None);
    }

    #[test]
    fn pick_read_mime_accepts_case_variant_spellings() {
        // MIME types and charset values are case-insensitive, and
        // real owners advertise the uppercase-charset spelling
        // (the X11 reader already tries it): an owner offering
        // only that spelling must not read as an empty clipboard.
        // The owner's exact spelling is returned, since
        // `SelectionRead` asks for the advertised type.
        assert_eq!(
            pick_read_mime(&["text/plain;charset=UTF-8".to_owned()]),
            Some("text/plain;charset=UTF-8")
        );
        assert_eq!(
            pick_read_mime(&["Text/Plain".to_owned()]),
            Some("Text/Plain")
        );
        // The UTF-8 spelling still outranks the unqualified one,
        // whatever case either arrives in.
        let types = vec![
            "text/plain".to_owned(),
            "text/plain;charset=UTF-8".to_owned(),
        ];
        assert_eq!(pick_read_mime(&types), Some("text/plain;charset=UTF-8"));
    }

    #[test]
    fn pick_read_mime_parses_parameter_spellings_and_ranks_by_encoding() {
        // Whitespace around the parameter separator/`=` and a
        // quoted charset value are ordinary MIME spellings; an
        // owner offering only one of them must not read as an
        // empty clipboard. The owner's exact spelling is kept.
        for spelling in [
            "text/plain; charset=UTF-8",
            "text/plain ;charset=UTF-8",
            "text/plain; charset = utf-8",
            "text/plain;charset=\"utf-8\"",
            "text/plain;format=flowed;charset=utf-8",
            "text/plain;charset=utf-8;format=flowed",
        ] {
            assert_eq!(
                pick_read_mime(&[spelling.to_owned()]),
                Some(spelling),
                "{spelling}"
            );
        }
        // An explicit UTF-8 type in any spelling outranks the
        // unqualified and legacy lossy types, and UTF8_STRING
        // outranks unqualified text/plain (whose bytes may be a
        // legacy encoding decoded lossily).
        let types = vec![
            "STRING".to_owned(),
            "text/plain".to_owned(),
            "text/plain; charset=UTF-8".to_owned(),
        ];
        assert_eq!(pick_read_mime(&types), Some("text/plain; charset=UTF-8"));
        let types = vec!["text/plain".to_owned(), "UTF8_STRING".to_owned()];
        assert_eq!(pick_read_mime(&types), Some("UTF8_STRING"));
        // A charset we cannot decode must not shadow a readable
        // legacy type, and on its own is not readable text here.
        let types = vec![
            "text/plain;charset=shift_jis".to_owned(),
            "STRING".to_owned(),
        ];
        assert_eq!(pick_read_mime(&types), Some("STRING"));
        assert_eq!(
            pick_read_mime(&["text/plain;charset=shift_jis".to_owned()]),
            None
        );
        // Decodable non-UTF-8 charsets are readable in their own
        // encoding rather than skipped or decoded as UTF-8.
        assert_eq!(
            pick_read_mime(&["text/plain;charset=UTF-16".to_owned()]),
            Some("text/plain;charset=UTF-16")
        );
        assert_eq!(
            pick_read_mime(&["text/plain; charset=ISO-8859-1".to_owned()]),
            Some("text/plain; charset=ISO-8859-1")
        );
    }

    #[test]
    fn decode_clipboard_text_honours_declared_charset() {
        // Spaced/quoted UTF-8 spellings decode strictly, like the
        // canonical one.
        assert_eq!(
            decode_clipboard_text("café".as_bytes(), "text/plain; charset=UTF-8").as_deref(),
            Some("café")
        );
        assert_eq!(
            decode_clipboard_text(&[0xff, b'a'], "text/plain;charset=\"utf-8\""),
            None
        );
        // UTF-16 (BOM, and explicit little-endian) decodes as
        // UTF-16, not as NUL-strewn mojibake or a failed read.
        let mut bom_le = vec![0xff, 0xfe];
        bom_le.extend("café".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(
            decode_clipboard_text(&bom_le, "text/plain;charset=UTF-16").as_deref(),
            Some("café")
        );
        let le: Vec<u8> = "café\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(
            decode_clipboard_text(&le, "text/plain; charset=utf-16le").as_deref(),
            Some("café")
        );
        // Latin-1 expands byte-wise; an unknown charset is a
        // failed decode, never lossy UTF-8 mojibake.
        assert_eq!(
            decode_clipboard_text(&[b'c', b'a', b'f', 0xe9], "text/plain;charset=iso-8859-1")
                .as_deref(),
            Some("café")
        );
        assert_eq!(
            decode_clipboard_text(&[0x82, 0xa0], "text/plain;charset=shift_jis"),
            None
        );
    }

    #[test]
    fn decode_clipboard_text_strips_one_trailing_nul_and_splits_by_mime() {
        let utf8 = "text/plain;charset=utf-8";
        assert_eq!(
            decode_clipboard_text(b"hello\0", utf8).as_deref(),
            Some("hello")
        );
        assert_eq!(
            decode_clipboard_text(b"hello", utf8).as_deref(),
            Some("hello")
        );
        assert_eq!(decode_clipboard_text(b"", utf8).as_deref(), Some(""));
        // A type promising UTF-8 fails strictly instead of
        // lossy-replacing bytes a snapshot would restore
        // corrupted; the unqualified spelling stays lossy and
        // STRING expands as Latin-1.
        assert_eq!(decode_clipboard_text(&[0xff, b'a'], utf8), None);
        // The uppercase-charset spelling promises UTF-8 just the
        // same: strict, not lossy.
        assert_eq!(
            decode_clipboard_text(&[0xff, b'a'], "text/plain;charset=UTF-8"),
            None
        );
        assert_eq!(decode_clipboard_text(&[0xff, b'a'], "UTF8_STRING"), None);
        assert_eq!(
            decode_clipboard_text(&[0xff, b'a'], "text/plain").as_deref(),
            Some("\u{fffd}a")
        );
        assert_eq!(
            decode_clipboard_text(&[0xe9], "STRING").as_deref(),
            Some("é")
        );
    }

    #[test]
    fn resolve_selection_reads_splits_refusal_from_failure() {
        let refused = || SelectionReadOutcome::Refused("refused".to_owned());
        let failed = || SelectionReadOutcome::Failed("drain failed".to_owned());
        // No owner signal yet: refused probes are the empty /
        // non-text clipboard, read quietly as no text.
        assert_eq!(
            resolve_selection_reads([refused(), refused()].into_iter(), false).unwrap(),
            ClipboardTextRead::Text(None)
        );
        // But an answered transfer that then failed is a real
        // read failure even with no owner signal — it must not
        // fold into the empty case a snapshot restores over.
        assert_eq!(
            resolve_selection_reads([failed(), refused()].into_iter(), false).unwrap_err(),
            "drain failed"
        );
        // A known text owner refusing is a failed read too.
        assert_eq!(
            resolve_selection_reads([refused()].into_iter(), true).unwrap_err(),
            "refused"
        );
        // A later spelling succeeding wins over an earlier
        // failure, and text stops the fold.
        assert_eq!(
            resolve_selection_reads(
                [
                    failed(),
                    SelectionReadOutcome::Read(ClipboardTextRead::Text(Some("hi".to_owned()))),
                ]
                .into_iter(),
                false
            )
            .unwrap(),
            ClipboardTextRead::Text(Some("hi".to_owned()))
        );
    }

    #[test]
    fn selection_read_call_outcome_splits_generic_refusal_from_specific_errors() {
        let refused = |error: zbus::Error| {
            matches!(
                selection_read_call_outcome(error),
                SelectionReadOutcome::Refused(_)
            )
        };
        // The generic failure reply is how an empty/non-text
        // clipboard (and a session without access) presents:
        // ambiguous, so it keeps the quiet pre-owner fold
        // whatever its message says.
        assert!(refused(
            zbus::fdo::Error::Failed("no selection".to_owned()).into()
        ));
        assert!(refused(
            zbus::fdo::Error::Failed("Clipboard not enabled".to_owned()).into()
        ));
        // Specific kinds cannot be an empty clipboard: an
        // invalid session, denied/unsupported access, a vanished
        // portal/interface, a dead bus, or a transport error is
        // a real read failure even before any owner signal, so
        // the caller warns and a snapshot retains nothing
        // instead of restoring "" over unretained contents.
        for error in [
            zbus::fdo::Error::InvalidArgs("Invalid session".to_owned()).into(),
            zbus::fdo::Error::AccessDenied("denied".to_owned()).into(),
            zbus::fdo::Error::NotSupported("unsupported".to_owned()).into(),
            zbus::fdo::Error::UnknownMethod("no method".to_owned()).into(),
            zbus::fdo::Error::UnknownInterface("no interface".to_owned()).into(),
            zbus::fdo::Error::ServiceUnknown("no service".to_owned()).into(),
            zbus::fdo::Error::NameHasNoOwner("no owner".to_owned()).into(),
            zbus::fdo::Error::Disconnected("disconnected".to_owned()).into(),
            zbus::fdo::Error::NoReply("no reply".to_owned()).into(),
            zbus::fdo::Error::IOError("io".to_owned()).into(),
            zbus::Error::InterfaceNotFound,
            zbus::Error::InvalidReply,
            zbus::Error::Failure("generic".to_owned()),
        ] {
            assert!(!refused(error));
        }
        // End to end through the fold: a specifically-kinded
        // refusal before any owner signal reports its error,
        // while generic refusals still read as no text.
        assert_eq!(
            resolve_selection_reads(
                [
                    selection_read_call_outcome(
                        zbus::fdo::Error::Failed("no selection".to_owned()).into()
                    ),
                    selection_read_call_outcome(
                        zbus::fdo::Error::InvalidArgs("Invalid session".to_owned()).into()
                    ),
                ]
                .into_iter(),
                false
            )
            .unwrap_err(),
            "portal SelectionRead call: \
             org.freedesktop.DBus.Error.InvalidArgs: Invalid session"
        );
        assert_eq!(
            resolve_selection_reads(
                [
                    selection_read_call_outcome(
                        zbus::fdo::Error::Failed("no selection".to_owned()).into()
                    ),
                    selection_read_call_outcome(
                        zbus::fdo::Error::Failed("no selection".to_owned()).into()
                    ),
                ]
                .into_iter(),
                false
            )
            .unwrap(),
            ClipboardTextRead::Text(None)
        );
    }

    #[test]
    fn read_fd_with_deadline_drains_pipe_and_times_out_on_stall() {
        use std::os::unix::net::UnixStream;
        let (mut writer, reader) = UnixStream::pair().unwrap();
        writer.write_all(b"clip text").unwrap();
        drop(writer);
        let bytes =
            read_fd_with_deadline(OwnedFd::from(reader), Duration::from_secs(2), usize::MAX)
                .unwrap();
        assert_eq!(bytes, b"clip text");

        // Writer held open, nothing sent: deadline, not a hang.
        let (_writer, reader) = UnixStream::pair().unwrap();
        let err = read_fd_with_deadline(OwnedFd::from(reader), Duration::from_millis(100), 1024)
            .unwrap_err();
        assert!(
            matches!(&err, ReadFdError::Failed(e) if e.contains("timed out")),
            "{err:?}"
        );

        // Past the cap the drain stops as TooLarge instead of
        // buffering the whole selection.
        let (mut writer, reader) = UnixStream::pair().unwrap();
        writer.write_all(b"0123456789").unwrap();
        drop(writer);
        let err =
            read_fd_with_deadline(OwnedFd::from(reader), Duration::from_secs(2), 4).unwrap_err();
        assert!(matches!(err, ReadFdError::TooLarge), "{err:?}");
    }

    #[test]
    fn write_fd_with_deadline_writes_and_times_out_on_stalled_reader() {
        use std::os::unix::net::UnixStream;
        let (writer, mut reader) = UnixStream::pair().unwrap();
        write_fd_with_deadline(OwnedFd::from(writer), b"clip text", Duration::from_secs(2))
            .unwrap();
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"clip text");

        // Reader held open but never reads: a payload larger than
        // the socket buffer must hit the deadline, not hang the
        // serving thread forever.
        let (writer, _reader) = UnixStream::pair().unwrap();
        let big = vec![b'x'; 4 * 1024 * 1024];
        let err = write_fd_with_deadline(OwnedFd::from(writer), &big, Duration::from_millis(100))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }
}
