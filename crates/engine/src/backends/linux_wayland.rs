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
//! Honest limits: the portal cannot report the cursor position (we
//! remember the last position we injected and report that), cannot
//! block physical input, and says nothing about windows — clipboard
//! (RemoteDesktop v2 selection) and window ops stay unavailable on
//! Wayland-native and keep their diagnostics. Global hotkeys have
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
}

pub(crate) type PortalResult<T> = Result<T, String>;

fn err(context: &str, e: impl std::fmt::Display) -> String {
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
        let restore_token = token_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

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

        Ok(Self {
            conn,
            session,
            streams,
            devices,
            last_pos: None,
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
    /// stream containing the point (else the first stream, clamped
    /// into it) and converts to stream-local coordinates, which is
    /// what `NotifyPointerMotionAbsolute` takes. Without any stream
    /// absolute motion is impossible through the portal — reported,
    /// not faked with relative guesses.
    pub fn pointer_move_absolute(&mut self, x: i32, y: i32) -> PortalResult<()> {
        let Some(stream) = pick_stream(&self.streams, x, y) else {
            return Err("portal session has no stream for absolute pointer motion".to_owned());
        };
        let local_x = (x - stream.x).clamp(0, stream.width.saturating_sub(1).max(0));
        let local_y = (y - stream.y).clamp(0, stream.height.saturating_sub(1).max(0));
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
        self.last_pos = Some((stream.x + local_x, stream.y + local_y));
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

/// The stream containing `(x, y)`, else the first stream (the caller
/// clamps into it — a macro aiming off-monitor lands on the nearest
/// edge of the granted monitor rather than nowhere).
fn pick_stream(streams: &[PortalStream], x: i32, y: i32) -> Option<PortalStream> {
    let placed: Vec<&PortalStream> = streams.iter().filter(|s| s.has_geometry).collect();
    placed
        .iter()
        .find(|s| x >= s.x && x < s.x + s.width && y >= s.y && y < s.y + s.height)
        .or_else(|| placed.first())
        .map(|s| **s)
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

/// Save the restore token `0600` (best-effort: a failed save only
/// costs a consent dialog next run, never the current session).
/// Load a saved portal restore token, if present and non-empty.
/// Shared by the RemoteDesktop and InputCapture clients (each has
/// its own token file).
pub(crate) fn load_restore_token(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub(crate) fn save_restore_token(path: &std::path::Path, token: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(path, token).is_ok() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Off every monitor: first stream (caller clamps).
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

    struct FakeRemoteDesktop(FakeLog);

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
            self.0.push("CreateSession".to_owned());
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
            self.0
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
            self.0.push("Start".to_owned());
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
            self.0.push(format!("Keysym {keysym:#x} {state}"));
        }

        fn notify_pointer_button(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            button: i32,
            state: u32,
        ) {
            self.0.push(format!("Button {button} {state}"));
        }

        fn notify_pointer_motion_absolute(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            stream: u32,
            x: f64,
            y: f64,
        ) {
            self.0
                .push(format!("MotionAbs stream={stream} x={x} y={y}"));
        }

        fn notify_pointer_axis_discrete(
            &self,
            _session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
            axis: u32,
            steps: i32,
        ) {
            self.0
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
            .serve_at(PORTAL_PATH, FakeRemoteDesktop(log.clone()))
            .unwrap()
            .serve_at(PORTAL_PATH, FakeScreenCast(log.clone()))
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

        // Second session presents the saved restore token.
        let client2 = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let _injector2 = PortalInjector::connect_on(client2, Some(token_path.clone())).unwrap();

        let entries = log.entries();
        assert_eq!(
            entries,
            vec![
                "CreateSession",
                "SelectDevices types=3 restore=-",
                "SelectSources types=1 cursor=1 persist_opts=false",
                "Start",
                "Keysym 0x61 1",
                "Keysym 0x61 0",
                "Button 272 1",
                "Button 272 0",
                "MotionAbs stream=42 x=1919 y=500",
                "AxisDiscrete axis=0 steps=-3",
                "OpenPipeWireRemote",
                "CreateSession",
                "SelectDevices types=3 restore=fake-token-1",
                "SelectSources types=1 cursor=1 persist_opts=false",
                "Start",
            ]
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&token_dir);
        let _ = daemon.kill();
    }
}
