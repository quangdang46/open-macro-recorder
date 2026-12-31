//! Native Wayland input injection through the xdg-desktop-portal
//! RemoteDesktop interface (ENG-10 Wayland-native slice).
//!
//! A Wayland compositor deliberately gives clients no way to inject
//! input into other windows, read the screen, or grab global keys —
//! the sanctioned path is the portal: the user grants consent in a
//! compositor dialog, and the app then asks the portal to synthesise
//! keyboard/pointer events. This module is that client for the
//! injection half:
//!
//! * One combined RemoteDesktop + ScreenCast session (the documented
//!   combined flow: `RemoteDesktop.CreateSession`, then
//!   `SelectDevices` + `ScreenCast.SelectSources` on the same session
//!   handle, then `RemoteDesktop.Start`). The ScreenCast half makes
//!   absolute pointer motion possible at all
//!   (`NotifyPointerMotionAbsolute` addresses a stream and stream-local
//!   coordinates, and the `Start` results carry each stream's
//!   position/size, which also gives honest screen geometry) and is
//!   the screen-capture source: `ScreenCast.OpenPipeWireRemote` on
//!   this same session hands the PipeWire remote to
//!   `linux_wayland_capture.rs`, so capture reuses this consent
//!   instead of popping a second dialog (the Screenshot portal was
//!   rejected for macro use: one file per shot, permission-store
//!   semantics that vary by desktop, and no stream to poll cheaply
//!   from FIND PIXEL/IMAGE loops).
//! * `persist_mode = 2` (persistent) with the restore token saved
//!   under the app config dir, so consent is a one-time dialog per
//!   machine instead of one per macro run. The token is a bearer
//!   capability for input injection: stored `0600`, never logged.
//! * The session is established lazily on the first injected event
//!   (first macro playback), never at app start, and a failure
//!   (no portal, consent denied, no RemoteDesktop implementation —
//!   wlroots compositors ship none) is cached and warned once by the
//!   caller, exactly like the X11 injector's unavailable state.
//! * If the compositor revokes the session mid-run, `Notify*` calls
//!   start failing; the error propagates so the caller drops the
//!   session and the next command re-establishes it (the restore
//!   token normally makes that silent).
//!
//! Clipboard rides this same session: `Clipboard.RequestClipboard`
//! is called before `Start` (the spec's only window for it) and
//! the `clipboard_enabled` verdict gates
//! `linux_wayland_clipboard.rs`; a clipboard refusal degrades
//! clipboard commands only, never injection/capture.
//!
//! Honest limits: the portal cannot report the cursor position (we
//! remember the last position we injected and report that), cannot
//! block physical input, and says nothing about windows — window
//! ops stay unavailable on Wayland-native and keep their
//! diagnostics. Global hotkeys have
//! their own client in `linux_wayland_hotkeys.rs`
//! (GlobalShortcuts portal), recording in
//! `linux_wayland_input_capture.rs` (InputCapture portal).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

use super::linux_wayland_clipboard::{request_clipboard, PortalClipboard, PortalClipboardStatus};

pub(crate) const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
pub(crate) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
pub(crate) const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// Device type bits (`SelectDevices` `types`, `Start` `devices`).
const DEVICE_KEYBOARD: u32 = 1;
const DEVICE_POINTER: u32 = 2;
/// Source type bit (`SelectSources` `types`): monitor.
const SOURCE_MONITOR: u32 = 1;
/// `persist_mode`: 0 = none, 1 = transient, 2 = persistent.
const PERSIST_PERSISTENT: u32 = 2;

/// evdev button codes for `NotifyPointerButton`.
pub const BTN_LEFT: i32 = 0x110;
pub const BTN_RIGHT: i32 = 0x111;
pub const BTN_MIDDLE: i32 = 0x112;

/// One screencast stream from the `Start` results: the node id
/// absolute motion addresses, plus its position/size in the
/// compositor's global (logical) coordinate space. `position`/`size`
/// are optional in the spec (monitor streams only, and the size is
/// logical, not pixels — a scaled monitor's PipeWire frames differ),
/// so `has_geometry` records whether they were present; a stream
/// without geometry can still be captured, just not addressed by
/// absolute motion. `pipewire_serial` (ScreenCast v6) is the
/// never-reused `object.serial` capture should target via
/// `PW_KEY_TARGET_OBJECT` when present, since node ids are recycled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortalStream {
    pub node_id: u32,
    pub pipewire_serial: Option<u64>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub has_geometry: bool,
}

/// A live portal RemoteDesktop session ready to inject input.
pub struct PortalInjector {
    conn: Connection,
    session: OwnedObjectPath,
    streams: Vec<PortalStream>,
    devices: u32,
    /// Last pointer position we injected (the portal has no cursor
    /// query; this is the honest approximation `get_cursor_pos`
    /// reports on Wayland-native).
    last_pos: Option<(i32, i32)>,
    /// Clipboard client for this session when `Start` reported
    /// `clipboard_enabled`; `None` (with `clipboard_unavailable`
    /// saying why) when the portal has no Clipboard implementation
    /// or declined — injection/capture carry on regardless.
    clipboard: Option<PortalClipboard>,
    clipboard_unavailable: Option<String>,
}

pub(crate) type PortalResult<T> = Result<T, String>;

pub(crate) fn err(context: &str, e: impl std::fmt::Display) -> String {
    format!("{context}: {e}")
}

/// Token unique enough for handle tokens (portal requires
/// `[A-Za-z0-9_]`): pid + a process-wide counter.
pub(crate) fn handle_token(tag: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("openrecorder_{tag}_{}_{n}", std::process::id())
}

/// The predictable request object path for a handle token:
/// `/org/freedesktop/portal/desktop/request/<sender>/<token>` where
/// `<sender>` is our unique bus name with `:` dropped and `.` -> `_`.
/// Subscribing to the `Response` signal on this path *before* the
/// method call closes the race where a fast portal answers before we
/// start listening.
pub(crate) fn request_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

/// One portal request round-trip (shared by the RemoteDesktop
/// injection client below and the GlobalShortcuts hotkey client):
/// subscribe to the `Response`
/// signal on the predictable request path for `token` (which the
/// caller already placed in the call's `handle_token` option),
/// then call the method and wait for the signal. Subscribing
/// before the call closes the race where a fast portal answers
/// before we start listening.
pub(crate) fn portal_request<B>(
    conn: &Connection,
    token: &str,
    iface: &str,
    method: &str,
    body: &B,
    timeout: Duration,
) -> PortalResult<HashMap<String, OwnedValue>>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let unique = conn
        .unique_name()
        .ok_or("session bus connection has no unique name")?
        .to_string();
    let want = request_path(&unique, token);
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(REQUEST_IFACE)
        .map_err(|e| err("match rule", e))?
        .member("Response")
        .map_err(|e| err("match rule", e))?
        .path(want.as_str())
        .map_err(|e| err("match rule", e))?
        .build();
    let iter = MessageIterator::for_match_rule(rule, conn, Some(1))
        .map_err(|e| err("subscribe to portal Response", e))?;
    let (tx, rx) = mpsc::channel::<(u32, HashMap<String, OwnedValue>)>();
    std::thread::spawn(move || {
        for msg in iter {
            let Ok(msg) = msg else { break };
            if let Ok(parsed) = msg
                .body()
                .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            {
                let _ = tx.send(parsed);
                break;
            }
        }
    });

    conn.call_method(Some(PORTAL_DEST), PORTAL_PATH, Some(iface), method, body)
        .map_err(|e| err(&format!("portal {method} call"), e))?;

    match rx.recv_timeout(timeout) {
        Ok((0, results)) => Ok(results),
        Ok((1, _)) => Err(format!("portal {method} cancelled by the user")),
        Ok((code, _)) => Err(format!("portal {method} failed (response {code})")),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("portal {method} timed out waiting for Response"))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(format!("portal {method}: Response stream closed"))
        }
    }
}

impl PortalInjector {
    /// Establish a session on the session bus, loading/saving the
    /// restore token at `token_path` (when given). Blocks while the
    /// consent dialog is up — callers invoke this on first injection
    /// during playback, never on a UI thread at startup.
    pub fn connect(token_path: Option<PathBuf>) -> PortalResult<Self> {
        let conn = Connection::session().map_err(|e| err("session bus unavailable", e))?;
        Self::connect_on(conn, token_path)
    }

    /// [`Self::connect`] over an existing connection (the fake-portal
    /// test drives this against a private bus).
    pub fn connect_on(conn: Connection, token_path: Option<PathBuf>) -> PortalResult<Self> {
        let restore_token = token_path.as_deref().and_then(load_restore_token);

        // CreateSession -> session_handle in the Response results.
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        let token = handle_token("create");
        let session_token = handle_token("session");
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("session_handle_token", Value::from(session_token.as_str()));
        let results = portal_request(
            &conn,
            &token,
            REMOTE_DESKTOP_IFACE,
            "CreateSession",
            &(options,),
            Duration::from_secs(30),
        )?;
        let session: OwnedObjectPath = results
            .get("session_handle")
            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
            .ok_or("portal CreateSession response carried no session_handle")?;

        // SelectDevices: keyboard + pointer, persistent consent.
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        let token = handle_token("devices");
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("types", Value::from(DEVICE_KEYBOARD | DEVICE_POINTER));
        options.insert("persist_mode", Value::from(PERSIST_PERSISTENT));
        if let Some(token) = &restore_token {
            options.insert("restore_token", Value::from(token.as_str()));
        }
        portal_request(
            &conn,
            &token,
            REMOTE_DESKTOP_IFACE,
            "SelectDevices",
            &(session.clone(), options),
            Duration::from_secs(30),
        )?;

        // SelectSources on the same session (combined flow): one
        // monitor stream, so absolute pointer motion has a target
        // and capture has a PipeWire node. No persist_mode /
        // restore_token here: for a combined session persistence is
        // managed exclusively through RemoteDesktop.SelectDevices
        // above, and the ScreenCast spec says those options must
        // not be used with a remote-desktop session.
        // cursor_mode is a bitmask value (1 = hidden, 2 = embedded,
        // 4 = metadata), not an index; setting a mode the portal
        // does not advertise closes the session, so query
        // AvailableCursorModes and prefer hidden — an embedded
        // cursor would pollute FIND PIXEL/IMAGE captures. When the
        // property cannot be read (older portal), omit the option:
        // the spec default is hidden.
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        let token = handle_token("sources");
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("types", Value::from(SOURCE_MONITOR));
        options.insert("multiple", Value::from(false));
        if let Some(mode) = available_cursor_modes(&conn).and_then(pick_cursor_mode) {
            options.insert("cursor_mode", Value::from(mode));
        }
        portal_request(
            &conn,
            &token,
            SCREENCAST_IFACE,
            "SelectSources",
            &(session.clone(), options),
            Duration::from_secs(30),
        )?;

        // RequestClipboard on the same session, before Start (the
        // Clipboard portal creates no session of its own and the
        // spec's only window is pre-Start). Best-effort: a portal
        // without a Clipboard implementation errors here, and that
        // must degrade clipboard commands only, never the
        // injection/capture session being established.
        let clipboard_request_error = request_clipboard(&conn, &session).err();

        // Start: the consent dialog. Generous timeout — the user may
        // need to read it; a hung portal still must not wedge a macro
        // forever.
        let token = handle_token("start");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        let results = portal_request(
            &conn,
            &token,
            REMOTE_DESKTOP_IFACE,
            "Start",
            &(session.clone(), "", options),
            Duration::from_secs(300),
        )?;

        let devices = results
            .get("devices")
            .and_then(|v| u32::try_from(v.clone()).ok())
            .unwrap_or(0);
        if devices & (DEVICE_KEYBOARD | DEVICE_POINTER) == 0 {
            return Err("portal granted neither keyboard nor pointer".to_owned());
        }
        let streams = results
            .get("streams")
            .map(parse_streams)
            .unwrap_or_default();

        // Persist the (possibly rotated) restore token, 0600: it is
        // a standing grant to inject input without a dialog.
        if let (Some(path), Some(token)) = (
            &token_path,
            results
                .get("restore_token")
                .and_then(|v| String::try_from(v.clone()).ok()),
        ) {
            save_restore_token(path, &token);
        }

        // Clipboard verdict from Start. Absent (portal predating
        // RemoteDesktop v2 clipboard) or false: clipboard commands
        // degrade with the reason kept for diagnostics; the
        // session itself is unaffected either way.
        let clipboard_enabled = results
            .get("clipboard_enabled")
            .and_then(|v| bool::try_from(v.clone()).ok())
            .unwrap_or(false);
        let (clipboard, clipboard_unavailable) = if clipboard_enabled {
            (
                Some(PortalClipboard::start(conn.clone(), session.clone())),
                None,
            )
        } else {
            let reason = match &clipboard_request_error {
                Some(e) => format!("clipboard not enabled by the portal ({e})"),
                None => "clipboard not enabled by the portal                          (clipboard_enabled absent or false in the Start results)"
                    .to_owned(),
            };
            (None, Some(reason))
        };

        Ok(Self {
            conn,
            session,
            streams,
            devices,
            last_pos: None,
            clipboard,
            clipboard_unavailable,
        })
    }

    fn notify<B>(&self, method: &str, body: &B) -> PortalResult<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                method,
                body,
            )
            .map(|_| ())
            .map_err(|e| err(&format!("portal {method}"), e))
    }

    pub fn has_keyboard(&self) -> bool {
        self.devices & DEVICE_KEYBOARD != 0
    }

    pub fn has_pointer(&self) -> bool {
        self.devices & DEVICE_POINTER != 0
    }

    /// Stream geometry for screen-size queries; empty when the
    /// portal granted input without a stream.
    pub fn streams(&self) -> &[PortalStream] {
        &self.streams
    }

    pub fn last_pos(&self) -> Option<(i32, i32)> {
        self.last_pos
    }

    /// Session object path, as an identity for state tied to this
    /// session (the PipeWire capture stream): a re-established
    /// session has a different path, which is how capture knows it
    /// may retry after a revoke instead of re-popping consent.
    pub fn session_path(&self) -> &str {
        self.session.as_str()
    }

    /// `ScreenCast.OpenPipeWireRemote` on this session: the fd to
    /// the PipeWire remote where the granted stream node lives.
    /// Only the screencast nodes are visible through it. This is
    /// what lets capture reuse the injection consent.
    pub fn open_pipewire_remote(&self) -> PortalResult<std::os::fd::OwnedFd> {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        let reply = self
            .conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(SCREENCAST_IFACE),
                "OpenPipeWireRemote",
                &(self.session.clone(), options),
            )
            .map_err(|e| err("portal OpenPipeWireRemote call", e))?;
        let fd: OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|e| err("portal OpenPipeWireRemote reply", e))?;
        Ok(std::os::fd::OwnedFd::from(fd))
    }

    /// Clipboard availability on this session, for diagnostics.
    pub fn clipboard_status(&self) -> PortalClipboardStatus {
        match &self.clipboard {
            Some(clipboard) => clipboard.status(),
            None => PortalClipboardStatus::Unavailable {
                reason: self
                    .clipboard_unavailable
                    .clone()
                    .unwrap_or_else(|| "clipboard not enabled by the portal".to_owned()),
            },
        }
    }

    fn clipboard(&self) -> PortalResult<&PortalClipboard> {
        self.clipboard.as_ref().ok_or_else(|| {
            self.clipboard_unavailable
                .clone()
                .unwrap_or_else(|| "clipboard not enabled by the portal".to_owned())
        })
    }

    /// Clipboard text through the portal. `Err` covers both
    /// "clipboard not enabled" and a failed read; neither implies
    /// the injection session is dead, so callers log and degrade
    /// the clipboard command instead of dropping the session.
    pub fn clipboard_get_text(&self) -> PortalResult<Option<String>> {
        self.clipboard()?.get_text()
    }

    pub fn clipboard_get_text_capped(
        &self,
        max_bytes: usize,
    ) -> PortalResult<crate::host::ClipboardTextRead> {
        self.clipboard()?.get_text_capped(max_bytes)
    }

    pub fn clipboard_has_non_text_content(&self) -> PortalResult<Option<bool>> {
        Ok(self.clipboard()?.has_non_text_content())
    }

    pub fn clipboard_set_text(&self, text: &str) -> PortalResult<()> {
        self.clipboard()?.set_text(text)
    }

    pub fn clipboard_clear(&self) -> PortalResult<()> {
        self.clipboard()?.clear()
    }

    /// Inject a keysym press (`state` 1) or release (`state` 0).
    pub fn key_keysym(&self, keysym: u32, pressed: bool) -> PortalResult<()> {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        self.notify(
            "NotifyKeyboardKeysym",
            &(
                self.session.clone(),
                options,
                keysym as i32,
                u32::from(pressed),
            ),
        )
    }

    /// Inject a pointer button press/release (evdev `BTN_*` code).
    pub fn pointer_button(&self, button: i32, pressed: bool) -> PortalResult<()> {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        self.notify(
            "NotifyPointerButton",
            &(self.session.clone(), options, button, u32::from(pressed)),
        )
    }

    /// Move the pointer to global compositor coordinates. Picks the
    /// stream containing the point (else the nearest stream,
    /// clamped into it) and converts to stream-local coordinates, which is
    /// what `NotifyPointerMotionAbsolute` takes. Without any stream
    /// absolute motion is impossible through the portal — reported,
    /// not faked with relative guesses.
    pub fn pointer_move_absolute(&mut self, x: i32, y: i32) -> PortalResult<()> {
        let Some(stream) = pick_stream(&self.streams, x, y) else {
            return Err("portal session has no stream for absolute pointer motion".to_owned());
        };
        let local_x = x
            .saturating_sub(stream.x)
            .clamp(0, stream.width.saturating_sub(1).max(0));
        let local_y = y
            .saturating_sub(stream.y)
            .clamp(0, stream.height.saturating_sub(1).max(0));
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        self.notify(
            "NotifyPointerMotionAbsolute",
            &(
                self.session.clone(),
                options,
                stream.node_id,
                f64::from(local_x),
                f64::from(local_y),
            ),
        )?;
        self.last_pos = Some((
            stream.x.saturating_add(local_x),
            stream.y.saturating_add(local_y),
        ));
        Ok(())
    }

    /// Discrete wheel steps. `axis` 0 = vertical, 1 = horizontal;
    /// positive steps scroll down/right (portal convention), so the
    /// caller converts from the Windows delta sign.
    pub fn pointer_axis_discrete(&self, axis: u32, steps: i32) -> PortalResult<()> {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        self.notify(
            "NotifyPointerAxisDiscrete",
            &(self.session.clone(), options, axis, steps),
        )
    }
}

/// Stream for an absolute point: the containing stream, or —
/// for a point in the dead rectangle of an offset multi-monitor
/// layout / off every monitor — the NEAREST stream, so the
/// caller's clamp lands on the edge the point neighbours.
/// Picking the first stream instead teleported such points to
/// the first monitor's far edge (a click recorded just below a
/// shorter second monitor played back on the first).
fn pick_stream(streams: &[PortalStream], x: i32, y: i32) -> Option<PortalStream> {
    streams
        .iter()
        // A degenerate stream (zero/negative size from a buggy
        // portal) has no addressable point: it must not win the
        // nearest contest at its origin and swallow a click that
        // belongs on a real monitor's edge.
        .filter(|s| s.has_geometry && s.width > 0 && s.height > 0)
        .min_by_key(|s| {
            let cx = x.clamp(s.x, s.x.saturating_add(s.width).saturating_sub(1).max(s.x));
            let cy = y.clamp(s.y, s.y.saturating_add(s.height).saturating_sub(1).max(s.y));
            // i128: an extreme target (hand-edited macro, wrapped
            // relative offset) against a monitor left of/above the
            // primary makes dx/dy ~2^31 each, whose squares sum
            // past i64::MAX — overflow-panicking in debug and
            // wrapping negative in release, which made the
            // FARTHEST monitor win and teleported the click there.
            let dx = i128::from(x) - i128::from(cx);
            let dy = i128::from(y) - i128::from(cy);
            dx * dx + dy * dy
        })
        .copied()
}

/// `AvailableCursorModes` bitmask from the ScreenCast interface, or
/// `None` when the property cannot be read (portal older than
/// ScreenCast v2, no ScreenCast implementation, …).
fn available_cursor_modes(conn: &Connection) -> Option<u32> {
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(SCREENCAST_IFACE, "AvailableCursorModes"),
        )
        .ok()?;
    let value: OwnedValue = reply.body().deserialize().ok()?;
    u32::try_from(value).ok()
}

/// Cursor mode to request from an `AvailableCursorModes` bitmask:
/// hidden (1) so captures are cursor-free, else metadata (4, also
/// cursor-free in the buffers), else embedded (2) as the last
/// resort. `None` for an empty/unknown mask — omit the option and
/// take the spec default (hidden) rather than risk the portal
/// closing the session over an unadvertised mode.
fn pick_cursor_mode(available: u32) -> Option<u32> {
    [1u32, 4, 2].into_iter().find(|mode| available & mode != 0)
}

/// Parse the `streams` result: `a(ua{sv})` with optional `position`
/// `(ii)`, `size` `(ii)` and `pipewire-serial` `t` properties.
/// Entries are kept even without geometry (the node is still
/// capturable); only a malformed top-level value yields empty.
fn parse_streams(value: &OwnedValue) -> Vec<PortalStream> {
    let Ok(entries) = Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(value.clone()) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .map(|(node_id, props)| {
            let position = props
                .get("position")
                .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok());
            let size = props
                .get("size")
                .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok());
            let (x, y) = position.unwrap_or((0, 0));
            let (width, height) = size.unwrap_or((0, 0));
            PortalStream {
                node_id,
                pipewire_serial: props
                    .get("pipewire-serial")
                    .and_then(|v| u64::try_from(v.clone()).ok()),
                x,
                y,
                width,
                height,
                has_geometry: position.is_some() && size.is_some(),
            }
        })
        .collect()
}

/// Largest restore-token file [`load_restore_token`] will read.
/// Portal restore tokens are short opaque strings; this is orders
/// of magnitude above any real one, so only a corrupted or
/// replaced file ever reaches it.
const MAX_RESTORE_TOKEN_BYTES: u64 = 64 * 1024;

/// Load a saved portal restore token, if present and non-empty.
/// Shared by the RemoteDesktop and InputCapture clients (each has
/// its own token file).
///
/// The read is bounded and refuses non-regular files: this runs
/// on the first playback injection / recording capture, with no
/// cancel once it starts, so a token path replaced by a FIFO or
/// device (or a symlink to one, e.g. `/dev/zero`) must fail fast
/// instead of blocking the open/read indefinitely, and a huge
/// regular file (sync corruption, a stray copy over the token)
/// must not be loaded whole. Either case reads as "no token":
/// the portal simply re-prompts for consent and the fresh token
/// overwrites the bad file on save. The size is checked from
/// metadata before reading and again on the bytes actually read,
/// so a file that grows between the two is still refused. The
/// path-metadata check alone does not cover a swap between it
/// and the open (a sync tool or cleanup racing the first
/// injection): the open is non-blocking and the OPENED fd is
/// judged regular and within the cap before any byte is read,
/// so a swapped-in FIFO fails fast instead of parking the open
/// and a swapped-in device is refused rather than streamed.
pub(crate) fn load_restore_token(path: &std::path::Path) -> Option<String> {
    load_restore_token_with(path, &mut || {})
}

/// [`load_restore_token`] with a seam invoked between the
/// metadata check and the open, so tests can swap the file at
/// exactly that point.
fn load_restore_token_with(
    path: &std::path::Path,
    before_open: &mut dyn FnMut(),
) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let md = std::fs::metadata(path).ok()?;
    if !md.is_file() || md.len() > MAX_RESTORE_TOKEN_BYTES {
        return None;
    }
    before_open();
    // `O_NONBLOCK` is inert on the regular file judged above,
    // but a FIFO swapped in since opens at once instead of
    // parking until a writer appears; the fd judgement below
    // then refuses it (and any device) before a byte is read.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let md = file.metadata().ok()?;
    if !md.is_file() || md.len() > MAX_RESTORE_TOKEN_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RESTORE_TOKEN_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_RESTORE_TOKEN_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let token = text.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// Save the restore token `0600` (best-effort: a failed save only
/// costs a consent dialog next run, never the current session).
pub(crate) fn save_restore_token(path: &std::path::Path, token: &str) {
    if let Some(parent) = path.parent() {
        let _ = crate::settings_store::ensure_config_dir(parent);
    }
    // Atomic tmp+rename with the tmp created `0600`: a plain
    // `fs::write` truncated the previous token before writing (a
    // crash/full disk mid-save left a torn token and cost a fresh
    // consent dialog) and created a new file at `0666 & umask`,
    // leaving this bearer capability world-readable until the
    // follow-up chmod. `write_json_atomic` is the app-private-store
    // writer with exactly the `0600` tmp semantics needed here.
    let _ = crate::settings_store::write_json_atomic(path, token);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_token_save_is_atomic_and_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-token-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("restore-token");
        // A pre-existing world-readable token file (older writer or
        // loose umask) must end up 0600 after a re-save, not keep
        // its mode through a truncate-write.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "old-token").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_restore_token(&path, "new-token");
        assert_eq!(load_restore_token(&path).as_deref(), Some("new-token"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let litter: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter left behind: {litter:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_token_load_rejects_oversize_and_non_regular_files() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-token-bound-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("restore-token");
        // A normal token still loads (trimmed, as before).
        std::fs::write(&path, "  real-token\n").unwrap();
        assert_eq!(load_restore_token(&path).as_deref(), Some("real-token"));
        // A token file replaced by a huge blob (sync corruption, a
        // stray copy) must read as "no token" — re-prompting for
        // consent — instead of being loaded whole on the first
        // playback/recording injection.
        std::fs::write(&path, "a".repeat(1024 * 1024)).unwrap();
        assert_eq!(load_restore_token(&path), None);
        // A FIFO in place of the token file must fail fast, not
        // block the open waiting for a writer that never comes.
        std::fs::remove_file(&path).unwrap();
        let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert_eq!(load_restore_token(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_token_load_rejects_fifo_swapped_in_after_metadata_check() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-token-swap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("restore-token");
        std::fs::write(&path, "real-token").unwrap();
        // The metadata check sees a small regular file; a sync
        // tool or cleanup then swaps a FIFO in before the open.
        // The load must still fail fast as "no token" instead of
        // parking in a blocking FIFO open on the first
        // playback/recording injection, where nothing polls a
        // stop flag.
        let swapped = path.clone();
        let loaded = load_restore_token_with(&path, &mut || {
            std::fs::remove_file(&swapped).unwrap();
            let c_path = std::ffi::CString::new(swapped.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        });
        assert_eq!(loaded, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    pub(crate) fn request_path_escapes_unique_name() {
        assert_eq!(
            request_path(":1.42", "tok"),
            "/org/freedesktop/portal/desktop/request/1_42/tok"
        );
    }

    #[test]
    fn pick_stream_prefers_containing_monitor() {
        let streams = [
            PortalStream {
                node_id: 1,
                pipewire_serial: None,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                has_geometry: true,
            },
            PortalStream {
                node_id: 2,
                pipewire_serial: Some(99),
                x: 1920,
                y: 0,
                width: 1280,
                height: 1024,
                has_geometry: true,
            },
        ];
        assert_eq!(pick_stream(&streams, 2000, 10).unwrap().node_id, 2);
        assert_eq!(pick_stream(&streams, 10, 10).unwrap().node_id, 1);
        // Dead rectangle below the shorter second monitor (right
        // of the first, below the second): the nearest stream
        // wins, so the caller's clamp lands on the edge the point
        // actually neighbours instead of teleporting to the first
        // monitor's far edge.
        assert_eq!(pick_stream(&streams, 2000, 1050).unwrap().node_id, 2);
        // Off every monitor: nearest stream (caller clamps).
        assert_eq!(pick_stream(&streams, -50, 5000).unwrap().node_id, 1);
        assert_eq!(pick_stream(&[], 0, 0), None);
        // A stream without geometry cannot take absolute motion.
        let unplaced = [PortalStream {
            has_geometry: false,
            ..streams[0]
        }];
        assert_eq!(pick_stream(&unplaced, 0, 0), None);
    }

    #[test]
    fn pick_stream_extreme_target_and_degenerate_stream() {
        // Monitor left of and above the primary (negative origin)
        // plus the primary. An extreme target — a hand-edited
        // macro or a relative offset that wrapped to i32::MAX —
        // is nearest the primary's far corner; the squared
        // distance to the negative monitor overflows i64, which
        // used to panic (debug) or wrap negative and pick that
        // farthest monitor (release), teleporting the click.
        let streams = [
            PortalStream {
                node_id: 1,
                pipewire_serial: None,
                x: -3840,
                y: -2160,
                width: 1920,
                height: 1080,
                has_geometry: true,
            },
            PortalStream {
                node_id: 2,
                pipewire_serial: None,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                has_geometry: true,
            },
        ];
        assert_eq!(
            pick_stream(&streams, i32::MAX, i32::MAX).unwrap().node_id,
            2
        );
        assert_eq!(
            pick_stream(&streams, i32::MIN, i32::MIN).unwrap().node_id,
            1
        );
        // A point on the negative monitor stays there (sign kept).
        assert_eq!(pick_stream(&streams, -3000, -2000).unwrap().node_id, 1);
        // A degenerate stream sitting exactly on the target must
        // not swallow the click: the real monitor wins, and a
        // lone degenerate stream is no stream at all.
        let degenerate = PortalStream {
            node_id: 3,
            pipewire_serial: None,
            x: 10,
            y: 10,
            width: 0,
            height: -1080,
            has_geometry: true,
        };
        assert_eq!(
            pick_stream(&[degenerate, streams[1]], 10, 10)
                .unwrap()
                .node_id,
            2
        );
        assert_eq!(pick_stream(&[degenerate], 10, 10), None);
    }

    #[test]
    fn parse_streams_reads_position_and_size() {
        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert(
            "position".to_owned(),
            OwnedValue::try_from(Value::from((1920i32, 0i32))).unwrap(),
        );
        props.insert(
            "size".to_owned(),
            OwnedValue::try_from(Value::from((1280i32, 1024i32))).unwrap(),
        );
        props.insert(
            "source_type".to_owned(),
            OwnedValue::try_from(Value::from(1u32)).unwrap(),
        );
        props.insert(
            "pipewire-serial".to_owned(),
            OwnedValue::try_from(Value::from(12345u64)).unwrap(),
        );
        // Second entry without geometry: kept (capturable), flagged.
        let value = OwnedValue::try_from(Value::from(vec![
            (7u32, props),
            (8u32, HashMap::<String, OwnedValue>::new()),
        ]))
        .unwrap();
        assert_eq!(
            parse_streams(&value),
            vec![
                PortalStream {
                    node_id: 7,
                    pipewire_serial: Some(12345),
                    x: 1920,
                    y: 0,
                    width: 1280,
                    height: 1024,
                    has_geometry: true,
                },
                PortalStream {
                    node_id: 8,
                    pipewire_serial: None,
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    has_geometry: false,
                },
            ]
        );
        // Garbage in, empty out — never a panic on portal data.
        let junk = OwnedValue::try_from(Value::from("nope")).unwrap();
        assert!(parse_streams(&junk).is_empty());
    }

    #[test]
    fn pick_cursor_mode_prefers_hidden_then_metadata() {
        assert_eq!(pick_cursor_mode(0b111), Some(1)); // hidden
        assert_eq!(pick_cursor_mode(0b110), Some(4)); // metadata over embedded
        assert_eq!(pick_cursor_mode(0b010), Some(2)); // embedded only
        assert_eq!(pick_cursor_mode(0), None);
    }

    // ---- fake portal over a private bus -------------------------
    //
    // No compositor/portal exists on the CI VM, so the protocol is
    // verified against a stub implementing the documented portal
    // contract (request paths from handle_token, Response signals,
    // combined RemoteDesktop+ScreenCast session, restore token).
    // Real-compositor consent behaviour stays a DOC-20 item.
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct FakeLog(Arc<Mutex<Vec<String>>>);

    impl FakeLog {
        fn push(&self, entry: String) {
            self.0.lock().unwrap().push(entry);
        }
        fn entries(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    fn fake_request_path(
        header: &zbus::message::Header<'_>,
        options: &HashMap<String, OwnedValue>,
    ) -> (String, String) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let token = options
            .get("handle_token")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_else(|| "notoken".to_owned());
        (sender.clone(), request_path(&sender, &token))
    }

    async fn fake_respond(
        conn: &zbus::Connection,
        sender: &str,
        path: &str,
        results: HashMap<String, OwnedValue>,
    ) {
        let _ = conn
            .emit_signal(
                Some(sender),
                path,
                REQUEST_IFACE,
                "Response",
                &(0u32, results),
            )
            .await;
    }

    struct FakeRemoteDesktop {
        log: FakeLog,
        clipboard_enabled: bool,
    }

    #[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
    impl FakeRemoteDesktop {
        async fn create_session(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            let session_token = options
                .get("session_handle_token")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_else(|| "session".to_owned());
            let session = format!(
                "/org/freedesktop/portal/desktop/session/{}/{session_token}",
                sender.trim_start_matches(':').replace('.', "_")
            );
            self.log.push("CreateSession".to_owned());
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "session_handle".to_owned(),
                OwnedValue::try_from(Value::from(
                    zbus::zvariant::ObjectPath::try_from(session.as_str()).unwrap(),
                ))
                .unwrap(),
            );
            fake_respond(conn, &sender, &path, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        async fn select_devices(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: OwnedObjectPath,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            let types = options
                .get("types")
                .and_then(|v| u32::try_from(v.clone()).ok())
                .unwrap_or(0);
            let restore = options
                .get("restore_token")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_else(|| "-".to_owned());
            self.log
                .push(format!("SelectDevices types={types} restore={restore}"));
            fake_respond(conn, &sender, &path, HashMap::new()).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        async fn start(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: OwnedObjectPath,
            _parent: String,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            self.log.push("Start".to_owned());
            let mut props: HashMap<String, OwnedValue> = HashMap::new();
            props.insert(
                "position".to_owned(),
                OwnedValue::try_from(Value::from((0i32, 0i32))).unwrap(),
            );
            props.insert(
                "size".to_owned(),
                OwnedValue::try_from(Value::from((1920i32, 1080i32))).unwrap(),
            );
            props.insert(
                "source_type".to_owned(),
                OwnedValue::try_from(Value::from(1u32)).unwrap(),
            );
            props.insert(
                "pipewire-serial".to_owned(),
                OwnedValue::try_from(Value::from(4242u64)).unwrap(),
            );
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "devices".to_owned(),
                OwnedValue::try_from(Value::from(3u32)).unwrap(),
            );
            results.insert(
                "clipboard_enabled".to_owned(),
                OwnedValue::try_from(Value::from(self.clipboard_enabled)).unwrap(),
            );
            results.insert(
                "restore_token".to_owned(),
                OwnedValue::try_from(Value::from("fake-token-1")).unwrap(),
            );
            results.insert(
                "streams".to_owned(),
                OwnedValue::try_from(Value::from(vec![(42u32, props)])).unwrap(),
            );
            fake_respond(conn, &sender, &path, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        fn notify_keyboard_keysym(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            keysym: i32,
            state: u32,
        ) {
            self.log.push(format!("Keysym {keysym:#x} {state}"));
        }

        fn notify_pointer_button(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            button: i32,
            state: u32,
        ) {
            self.log.push(format!("Button {button} {state}"));
        }

        fn notify_pointer_motion_absolute(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            stream: u32,
            x: f64,
            y: f64,
        ) {
            self.log
                .push(format!("MotionAbs stream={stream} x={x} y={y}"));
        }

        fn notify_pointer_axis_discrete(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            axis: u32,
            steps: i32,
        ) {
            self.log
                .push(format!("AxisDiscrete axis={axis} steps={steps}"));
        }
    }

    struct FakeScreenCast(FakeLog);

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl FakeScreenCast {
        #[zbus(property, name = "AvailableCursorModes")]
        fn available_cursor_modes(&self) -> u32 {
            0b111 // hidden | embedded | metadata
        }

        async fn select_sources(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: OwnedObjectPath,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            let types = options
                .get("types")
                .and_then(|v| u32::try_from(v.clone()).ok())
                .unwrap_or(0);
            let cursor = options
                .get("cursor_mode")
                .and_then(|v| u32::try_from(v.clone()).ok())
                .map(|m| m.to_string())
                .unwrap_or_else(|| "-".to_owned());
            // Combined-session persistence belongs to RemoteDesktop:
            // SelectSources must carry neither persist_mode nor
            // restore_token.
            let persist =
                options.contains_key("persist_mode") || options.contains_key("restore_token");
            self.0.push(format!(
                "SelectSources types={types} cursor={cursor} persist_opts={persist}"
            ));
            fake_respond(conn, &sender, &path, HashMap::new()).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        fn open_pipe_wire_remote(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
        ) -> OwnedFd {
            self.0.push("OpenPipeWireRemote".to_owned());
            // A pipe read end stands in for the PipeWire remote fd;
            // the capture module's real-daemon test covers the rest.
            let (read, _write) = std::os::unix::net::UnixStream::pair().unwrap();
            OwnedFd::from(std::os::fd::OwnedFd::from(read))
        }
    }

    #[derive(Default)]
    struct FakeClipboardState {
        set_selection_calls: u32,
    }

    struct FakeClipboard {
        log: FakeLog,
        state: Arc<Mutex<FakeClipboardState>>,
        fail_request: bool,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Clipboard")]
    impl FakeClipboard {
        fn request_clipboard(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
        ) -> Result<(), zbus::fdo::Error> {
            self.log.push("RequestClipboard".to_owned());
            if self.fail_request {
                return Err(zbus::fdo::Error::NotSupported(
                    "no clipboard implementation".to_owned(),
                ));
            }
            Ok(())
        }

        async fn set_selection(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            session: OwnedObjectPath,
            options: HashMap<String, OwnedValue>,
        ) {
            let mime_types = options
                .get("mime_types")
                .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
                .unwrap_or_default();
            self.log
                .push(format!("SetSelection mime_types={mime_types:?}"));
            // First selection: confirm ownership, then ask for the
            // bytes twice — once as text (served), once as an image
            // type we never advertised (must be refused). Second
            // selection: another app copies, ownership moves away
            // offering only text/plain. Later selections: quiet.
            let call = {
                let mut state = self.state.lock().unwrap();
                state.set_selection_calls += 1;
                state.set_selection_calls
            };
            if call == 2 {
                let mut owner_options: HashMap<String, OwnedValue> = HashMap::new();
                owner_options.insert(
                    "mime_types".to_owned(),
                    OwnedValue::try_from(Value::from(vec!["text/plain"])).unwrap(),
                );
                owner_options.insert(
                    "session_is_owner".to_owned(),
                    OwnedValue::try_from(Value::from(false)).unwrap(),
                );
                let _ = conn
                    .emit_signal(
                        None::<&str>,
                        PORTAL_PATH,
                        super::super::linux_wayland_clipboard::CLIPBOARD_IFACE,
                        "SelectionOwnerChanged",
                        &(session.clone(), owner_options),
                    )
                    .await;
            }
            if call == 1 {
                let mut owner_options: HashMap<String, OwnedValue> = HashMap::new();
                owner_options.insert(
                    "mime_types".to_owned(),
                    OwnedValue::try_from(Value::from(mime_types)).unwrap(),
                );
                owner_options.insert(
                    "session_is_owner".to_owned(),
                    OwnedValue::try_from(Value::from(true)).unwrap(),
                );
                let _ = conn
                    .emit_signal(
                        None::<&str>,
                        PORTAL_PATH,
                        super::super::linux_wayland_clipboard::CLIPBOARD_IFACE,
                        "SelectionOwnerChanged",
                        &(session.clone(), owner_options),
                    )
                    .await;
                for (mime, serial) in [("text/plain;charset=utf-8", 7u32), ("image/png", 8u32)] {
                    let _ = conn
                        .emit_signal(
                            None::<&str>,
                            PORTAL_PATH,
                            super::super::linux_wayland_clipboard::CLIPBOARD_IFACE,
                            "SelectionTransfer",
                            &(session.clone(), mime, serial),
                        )
                        .await;
                }
            }
        }

        fn selection_read(&self, _session: OwnedObjectPath, mime: String) -> OwnedFd {
            self.log.push(format!("SelectionRead mime={mime}"));
            let (read, mut write) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::io::Write as _;
            write.write_all(b"from-other-owner").unwrap();
            drop(write);
            OwnedFd::from(std::os::fd::OwnedFd::from(read))
        }

        fn selection_write(&self, _session: OwnedObjectPath, serial: u32) -> OwnedFd {
            self.log.push(format!("SelectionWrite serial={serial}"));
            let (read, write) = std::os::unix::net::UnixStream::pair().unwrap();
            let log = self.log.clone();
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut text = String::new();
                let mut read = read;
                let _ = read.read_to_string(&mut text);
                log.push(format!("TransferData serial={serial} text={text:?}"));
            });
            OwnedFd::from(std::os::fd::OwnedFd::from(write))
        }

        fn selection_write_done(&self, _session: OwnedObjectPath, serial: u32, success: bool) {
            self.log.push(format!(
                "SelectionWriteDone serial={serial} success={success}"
            ));
        }
    }

    #[test]
    fn portal_session_against_fake_portal() {
        use std::io::{BufRead, BufReader};
        // Private session bus; skip (not fail) where dbus-daemon is
        // unavailable — the unit tests above still cover the math.
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args([
                "--session",
                "--print-address=1",
                "--print-pid=1",
                "--nofork",
            ])
            .stdout(std::process::Stdio::piped())
            // The daemon must not inherit our stderr pipe: on a
            // test panic it would keep the pipe (and any `| tail`)
            // open forever.
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let mut lines = BufReader::new(daemon.stdout.take().unwrap()).lines();
        let Some(Ok(address)) = lines.next() else {
            let _ = daemon.kill();
            return;
        };

        let log = FakeLog::default();
        let server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name(PORTAL_DEST)
            .unwrap()
            .serve_at(
                PORTAL_PATH,
                FakeRemoteDesktop {
                    log: log.clone(),
                    clipboard_enabled: true,
                },
            )
            .unwrap()
            .serve_at(PORTAL_PATH, FakeScreenCast(log.clone()))
            .unwrap()
            .serve_at(
                PORTAL_PATH,
                FakeClipboard {
                    log: log.clone(),
                    state: Arc::default(),
                    fail_request: false,
                },
            )
            .unwrap()
            .build()
            .unwrap();

        let token_dir =
            std::env::temp_dir().join(format!("openrecorder-portal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&token_dir);
        let token_path = token_dir.join("token");

        let client = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let mut injector = PortalInjector::connect_on(client, Some(token_path.clone())).unwrap();
        assert!(injector.has_keyboard() && injector.has_pointer());
        assert_eq!(
            injector.streams(),
            &[PortalStream {
                node_id: 42,
                pipewire_serial: Some(4242),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                has_geometry: true,
            }]
        );
        // Restore token persisted, owner-only.
        assert_eq!(
            std::fs::read_to_string(&token_path).unwrap(),
            "fake-token-1"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&token_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        injector.key_keysym(0x61, true).unwrap();
        injector.key_keysym(0x61, false).unwrap();
        injector.pointer_button(BTN_LEFT, true).unwrap();
        injector.pointer_button(BTN_LEFT, false).unwrap();
        // Off-monitor aim clamps into the granted stream.
        injector.pointer_move_absolute(2000, 500).unwrap();
        assert_eq!(injector.last_pos(), Some((1919, 500)));
        injector.pointer_axis_discrete(0, -3).unwrap();
        // Capture reuses this session's consent via the PipeWire fd.
        let pw_fd = injector.open_pipewire_remote().unwrap();
        assert!(std::os::fd::AsRawFd::as_raw_fd(&pw_fd) >= 0);

        // Clipboard on the same session: enabled at Start, read
        // probes before any owner signal, set advertises and the
        // transfer round-trips through SelectionWrite's fd, an
        // unadvertised MIME type is refused, ownership moving away
        // makes reads go back through SelectionRead (asking only
        // for the advertised text/plain), clear reads as empty.
        assert_eq!(
            injector.clipboard_status(),
            PortalClipboardStatus::Enabled {
                session_is_owner: false
            }
        );
        assert_eq!(
            injector.clipboard_get_text().unwrap().as_deref(),
            Some("from-other-owner")
        );
        injector.clipboard_set_text("hello portal").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let entries = log.entries();
            let done = entries
                .iter()
                .any(|e| e == "TransferData serial=7 text=\"hello portal\"")
                && entries
                    .iter()
                    .any(|e| e == "SelectionWriteDone serial=7 success=true")
                && entries
                    .iter()
                    .any(|e| e == "SelectionWriteDone serial=8 success=false");
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "clipboard transfer did not complete: {entries:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            injector.clipboard_get_text().unwrap().as_deref(),
            Some("hello portal"),
            "own selection is answered locally, not read back"
        );
        // Second SetSelection makes the fake move ownership away
        // (OwnerChanged session_is_owner=false, text/plain only);
        // reads then fetch the other owner's text.
        injector.clipboard_set_text("second").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if injector.clipboard_get_text().unwrap().as_deref() == Some("from-other-owner")
                && log
                    .entries()
                    .iter()
                    .any(|e| e == "SelectionRead mime=text/plain")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "read after owner change did not land: {:?}",
                log.entries()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        injector.clipboard_clear().unwrap();
        assert_eq!(injector.clipboard_get_text().unwrap().as_deref(), Some(""));

        // Second session presents the saved restore token.
        let client2 = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let _injector2 = PortalInjector::connect_on(client2, Some(token_path.clone())).unwrap();

        let entries = log.entries();
        // Deterministic prefix: RequestClipboard lands before Start
        // (the spec's only window), on both sessions.
        assert_eq!(
            &entries[..5],
            [
                "CreateSession",
                "SelectDevices types=3 restore=-",
                "SelectSources types=1 cursor=1 persist_opts=false",
                "RequestClipboard",
                "Start",
            ]
        );
        for expected in [
            "Keysym 0x61 1",
            "Keysym 0x61 0",
            "Button 272 1",
            "Button 272 0",
            "MotionAbs stream=42 x=1919 y=500",
            "AxisDiscrete axis=0 steps=-3",
            "OpenPipeWireRemote",
            "SelectionRead mime=text/plain;charset=utf-8",
            "SetSelection mime_types=[\"text/plain;charset=utf-8\", \"text/plain\"]",
            "SelectionWrite serial=7",
            "TransferData serial=7 text=\"hello portal\"",
            "SelectionWriteDone serial=7 success=true",
            "SelectionWriteDone serial=8 success=false",
            "SelectionRead mime=text/plain",
            "SelectDevices types=3 restore=fake-token-1",
        ] {
            assert!(
                entries.iter().any(|e| e == expected),
                "missing {expected:?} in {entries:?}"
            );
        }
        // No SelectionWrite for the refused image transfer, and the
        // second session also requests clipboard before Start.
        assert!(!entries.iter().any(|e| e == "SelectionWrite serial=8"));
        let second_create = entries.iter().rposition(|e| e == "CreateSession").unwrap();
        assert_eq!(
            &entries[second_create..],
            [
                "CreateSession",
                "SelectDevices types=3 restore=fake-token-1",
                "SelectSources types=1 cursor=1 persist_opts=false",
                "RequestClipboard",
                "Start",
            ]
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&token_dir);
        let _ = daemon.kill();
    }

    #[test]
    fn portal_clipboard_refused_degrades_clipboard_only() {
        use std::io::{BufRead, BufReader};
        // RequestClipboard errors (no Clipboard implementation) and
        // Start reports clipboard_enabled=false: the session and
        // injection must still work, clipboard ops fail honestly.
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args([
                "--session",
                "--print-address=1",
                "--print-pid=1",
                "--nofork",
            ])
            .stdout(std::process::Stdio::piped())
            // The daemon must not inherit our stderr pipe: on a
            // test panic it would keep the pipe (and any `| tail`)
            // open forever.
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let mut lines = BufReader::new(daemon.stdout.take().unwrap()).lines();
        let Some(Ok(address)) = lines.next() else {
            let _ = daemon.kill();
            return;
        };
        let log = FakeLog::default();
        let server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name(PORTAL_DEST)
            .unwrap()
            .serve_at(
                PORTAL_PATH,
                FakeRemoteDesktop {
                    log: log.clone(),
                    clipboard_enabled: false,
                },
            )
            .unwrap()
            .serve_at(PORTAL_PATH, FakeScreenCast(log.clone()))
            .unwrap()
            .serve_at(
                PORTAL_PATH,
                FakeClipboard {
                    log: log.clone(),
                    state: Arc::default(),
                    fail_request: true,
                },
            )
            .unwrap()
            .build()
            .unwrap();
        let client = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let injector = PortalInjector::connect_on(client, None).unwrap();
        injector.key_keysym(0x61, true).unwrap();
        match injector.clipboard_status() {
            PortalClipboardStatus::Unavailable { reason } => {
                assert!(reason.contains("RequestClipboard"), "{reason}");
            }
            other => panic!("expected clipboard unavailable, got {other:?}"),
        }
        assert!(injector.clipboard_get_text().is_err());
        assert!(injector.clipboard_set_text("x").is_err());
        assert!(injector.clipboard_clear().is_err());
        let entries = log.entries();
        assert!(
            entries.iter().any(|e| e == "RequestClipboard"),
            "{entries:?}"
        );
        assert!(
            entries.iter().any(|e| e == "Keysym 0x61 1"),
            "injection unaffected: {entries:?}"
        );
        assert!(
            !entries.iter().any(|e| e.starts_with("SetSelection")),
            "no selection advertised without clipboard grant: {entries:?}"
        );
        drop(server);
        let _ = daemon.kill();
    }
}
